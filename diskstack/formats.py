"""Disk formats, image files, and working out which is which.

diskstack needs one disk format for the whole run: it is the list of sectors
the disk is supposed to have, and without it a merge cannot say what is
missing.  Auto-detection reads the geometry out of whichever input can state
it most directly -- an IMG boot sector, an IMD track header, or failing that
a scan of the first few cylinders of a flux capture.
"""

from __future__ import annotations

import functools
import struct
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Sequence, Tuple

from diskstack._vendor.greaseweazle import error as gw_error
from diskstack._vendor.greaseweazle.codec import codec as gw_codec
from diskstack._vendor.greaseweazle.codec.amiga import amigados
from diskstack._vendor.greaseweazle.codec.apple2 import apple2_gcr
from diskstack._vendor.greaseweazle.codec.commodore import c64_gcr
from diskstack._vendor.greaseweazle.codec.ibm import ibm
from diskstack._vendor.greaseweazle.image.adf import ADF
from diskstack._vendor.greaseweazle.image.hfe import HFE
from diskstack._vendor.greaseweazle.image.imd import IMD
from diskstack._vendor.greaseweazle.image.img import IMG
from diskstack._vendor.greaseweazle.image.kryoflux import KryoFlux
from diskstack._vendor.greaseweazle.image.scp import SCP
from diskstack._vendor.greaseweazle.track import PLL, PLLTrack

from diskstack import gcr
from diskstack.errors import DiskStackError
from diskstack.filler import make_filler

# ibm.scan is excluded on purpose: it makes each track its own format, so it
# cannot state what the disk should contain, which is what a merge needs.
SUPPORTED_PREFIXES = ('ibm.', 'amiga.')
SUPPORTED_GCR_FORMATS = frozenset({
    'commodore.1541',
    'commodore.1571',
    'apple2.appledos.140',
    'apple2.prodos.140',
    'apple2.nofs.140',
})
EXCLUDED_FORMATS = frozenset({'ibm.scan'})
SCAN_CYLS = 5
PROBE_CYLS = 84

# Standard byte sizes for Commodore D64/D71 (with or without error-byte tail)
# and Apple II 140K sector images.
D64_35_SIZE = 174848
D64_35_ERR_SIZE = 174848 + 683
D64_40_SIZE = 196608
D64_40_ERR_SIZE = 196608 + 768
D71_SIZE = 349696
D71_ERR_SIZE = 349696 + 1366
APPLE2_140_SIZE = 143360


class GCRTrack:
    """Pure-Python sector container for one Commodore or Apple II track."""

    def __init__(self, cyl: int, head: int, codec: str,
                 sec_order: Sequence[int],
                 sectors: Optional[Dict[int, bytes]] = None,
                 errors: Optional[Dict[int, int]] = None) -> None:
        self.cyl = cyl
        self.head = head
        self.codec = codec
        self.sec_order = list(sec_order)
        self.sectors: Dict[int, bytes] = {} if sectors is None else dict(sectors)
        self.errors: Dict[int, int] = {} if errors is None else dict(errors)


def is_gcr_format(fmt: gw_codec.DiskDef) -> bool:
    """True if ``fmt`` uses Commodore or Apple II GCR track definitions."""
    return any(isinstance(td, (c64_gcr.C64GCRDef, apple2_gcr.Apple2GCRDef))
               for td in fmt.track_map.values())


def gcr_track_spec(tdef) -> Tuple[str, List[int]]:
    """Return ``(codec_name, image_sector_order)`` for a GCR TrackDef."""
    if isinstance(tdef, c64_gcr.C64GCRDef):
        return gcr.C64_GCR, list(range(tdef.secs))
    if isinstance(tdef, apple2_gcr.Apple2GCRDef):
        return gcr.APPLE2_GCR, list(tdef.secs)
    raise DiskStackError(f'Not a GCR track definition: {type(tdef).__name__}')


class GCRImage:
    """Pure-Python reader/writer for .d64, .d71, .do, .po and .dsk images.

    Upstream Greaseweazle's D64/D71/DO/PO classes instantiate ``C64GCR`` or
    ``Apple2GCR``, which refuse to construct when ``optimised.enabled`` is
    False.  Reading and writing flat GCR images directly from ``DiskDef``
    track definitions avoids that dependency while honouring D71 sequential
    head order, D64/D71 error-byte tails, and Apple II DOS/ProDOS skews.
    """

    def __init__(self, name: str, fmt: gw_codec.DiskDef, kind: str) -> None:
        self.filename = name
        self.fmt = fmt
        self.kind = kind
        self.sequential = (kind == 'd71')
        self.to_track: Dict[Tuple[int, int], GCRTrack] = {}
        self.data_size = 0

    def track_list(self) -> List[Tuple[int, int]]:
        tracks = self.fmt.tracks
        if self.sequential:
            return [(c, h) for h in tracks.heads for c in tracks.cyls]
        return [(c, h) for c in tracks.cyls for h in tracks.heads]

    def get_track(self, cyl: int, head: int) -> Optional[GCRTrack]:
        return self.to_track.get((cyl, head))

    @classmethod
    def from_file(cls, name: str, fmt: gw_codec.DiskDef,
                  _opts: Optional[dict] = None) -> 'GCRImage':
        path = Path(name)
        kind = path.suffix.lower().lstrip('.')
        _validate_gcr_extension(path, kind, fmt)
        img = cls(name, fmt, kind)
        raw = path.read_bytes()
        data_bytes, err_tail = _split_gcr_error_tail(raw, kind)
        img.data_size = len(data_bytes)
        pos = 0
        sec_idx = 0
        for cyl, head in img.track_list():
            tdef = fmt.track_map.get((cyl, head))
            if tdef is None:
                continue
            codec_name, order = gcr_track_spec(tdef)
            sectors: Dict[int, bytes] = {}
            errors: Dict[int, int] = {}
            for sec_id in order:
                if pos + gcr.SECTOR_SIZE <= len(data_bytes):
                    sectors[sec_id] = data_bytes[pos:pos + gcr.SECTOR_SIZE]
                    if err_tail is not None and sec_idx < len(err_tail):
                        errors[sec_id] = err_tail[sec_idx]
                pos += gcr.SECTOR_SIZE
                sec_idx += 1
            if sectors:
                img.to_track[cyl, head] = GCRTrack(
                    cyl, head, codec_name, order, sectors, errors)
        return img


def _split_gcr_error_tail(raw: bytes, kind: str
                          ) -> Tuple[bytes, Optional[bytes]]:
    """Separate optional D64/D71 per-sector error bytes from sector payloads."""
    n = len(raw)
    if kind == 'd64':
        if n == D64_35_ERR_SIZE:
            return raw[:D64_35_SIZE], raw[D64_35_SIZE:]
        if n == D64_40_ERR_SIZE:
            return raw[:D64_40_SIZE], raw[D64_40_SIZE:]
    elif kind == 'd71' and n == D71_ERR_SIZE:
        return raw[:D71_SIZE], raw[D71_SIZE:]
    return raw, None


def _validate_gcr_extension(path: Path, kind: str,
                            fmt: gw_codec.DiskDef) -> None:
    """Reject obvious container/format mismatches with a clear message."""
    if not is_gcr_format(fmt):
        raise DiskStackError(
            f'{path}: .{kind} is a GCR image and does not match this format')
    sample = fmt.track_map.get((0, 0))
    if kind == 'd64' and not (
            isinstance(sample, c64_gcr.C64GCRDef) and fmt.heads == 1):
        raise DiskStackError(
            f'{path}: .d64 requires commodore.1541 format')
    if kind == 'd71' and not (
            isinstance(sample, c64_gcr.C64GCRDef) and fmt.heads == 2):
        raise DiskStackError(
            f'{path}: .d71 requires commodore.1571 format')
    if kind in ('do', 'po', 'dsk') and not isinstance(
            sample, apple2_gcr.Apple2GCRDef):
        raise DiskStackError(
            f'{path}: .{kind} requires an Apple II GCR format')


READERS = {'.scp': (SCP, 'scp'), '.img': (IMG, 'img'), '.ima': (IMG, 'img'),
           '.adf': (ADF, 'adf'), '.imd': (IMD, 'imd'), '.st': (IMG, 'img'),
           '.raw': (KryoFlux, 'kryoflux'), '.hfe': (HFE, 'hfe'),
           '.d64': (GCRImage, 'd64'), '.d71': (GCRImage, 'd71'),
           '.do': (GCRImage, 'do'), '.po': (GCRImage, 'po'),
           '.dsk': (GCRImage, 'dsk')}
WRITERS = {'.img': IMG, '.ima': IMG, '.adf': ADF, '.imd': IMD, '.st': IMG,
           '.d64': GCRImage, '.d71': GCRImage, '.do': GCRImage,
           '.po': GCRImage, '.dsk': GCRImage}

# Inputs that have to be decoded, and inputs that are a flat run of sector
# payloads with no per-sector framing at all.
FLUX_KINDS = frozenset({'scp', 'kryoflux', 'hfe'})
FLAT_KINDS = frozenset({'img', 'adf', 'd64', 'd71', 'do', 'po', 'dsk'})
GCR_KINDS = frozenset({'d64', 'd71', 'do', 'po', 'dsk'})

# Every standard geometry this tool supports has a distinct raw image size.
SIZE_FORMATS = {
    163840: 'ibm.160', 184320: 'ibm.180', 327680: 'ibm.320',
    368640: 'ibm.360', 737280: 'ibm.720', 819200: 'ibm.800',
    901120: 'amiga.amigados', 1228800: 'ibm.1200', 1474560: 'ibm.1440',
    1720320: 'ibm.1680', 1802240: 'amiga.amigados_hd', 2949120: 'ibm.2880',
}


def expected_image_size(kind: str, actual_size: int,
                        sector_bytes: int, sector_count: int) -> int:
    """Expected byte length of a flat sector image, allowing D64/D71 error tails."""
    if kind in ('d64', 'd71') and actual_size == sector_bytes + sector_count:
        return actual_size
    return sector_bytes


def supported_formats() -> List[str]:
    """Names of the disk formats diskstack can merge."""
    all_fmts = gw_codec.get_all_formats('', gw_codec.DiskDef_File(name=None))
    return sorted(f for f in all_fmts
                  if f in SUPPORTED_GCR_FORMATS
                  or (f.startswith(SUPPORTED_PREFIXES)
                      and f not in EXCLUDED_FORMATS))


def get_format(name: str) -> gw_codec.DiskDef:
    """Look up a disk format by name, or explain why it is not usable."""
    if (name in EXCLUDED_FORMATS
            or (name not in SUPPORTED_GCR_FORMATS
                and not name.startswith(SUPPORTED_PREFIXES))):
        raise DiskStackError(
            f"Unsupported format '{name}'. diskstack handles IBM FM/MFM, "
            f"AmigaDOS MFM, Commodore 1541/1571 GCR, and Apple II 16-sector "
            f"GCR.\nSupported: {', '.join(supported_formats())}")
    try:
        fmt = gw_codec.get_diskdef(name)
    except gw_error.Fatal as exc:
        raise DiskStackError(f"Bad format '{name}': {exc}") from exc
    if fmt is None:
        raise DiskStackError(
            f"Unknown format '{name}'.\nSupported: "
            f"{', '.join(supported_formats())}")
    return fmt


class Geometry:
    """Enough shape to pick a disk format: cylinders, heads, sectors, size."""

    def __init__(self, cyls: int, heads: int, nsec: int, secsz: int,
                 amiga: bool = False, codec: str = '') -> None:
        self.cyls, self.heads = cyls, heads
        self.nsec, self.secsz, self.amiga = nsec, secsz, amiga
        self.codec = codec or ('amiga' if amiga else '')

    def __str__(self) -> str:
        if self.codec == gcr.C64_GCR:
            kind = 'Commodore GCR'
        elif self.codec == gcr.APPLE2_GCR:
            kind = 'Apple II GCR'
        elif self.amiga:
            kind = 'AmigaDOS'
        else:
            kind = 'IBM'
        return (f'{kind} {self.cyls} cyls, {self.heads} heads, '
                f'{self.nsec} sectors of {self.secsz} bytes')


@functools.lru_cache(maxsize=None)
def _format_geometry(name: str) -> Optional[Geometry]:
    fmt = gw_codec.get_diskdef(name)
    tdef = fmt.track_map.get((0, 0))
    if isinstance(tdef, c64_gcr.C64GCRDef):
        return Geometry(fmt.cyls, fmt.heads, tdef.secs, gcr.SECTOR_SIZE,
                        codec=gcr.C64_GCR)
    if isinstance(tdef, apple2_gcr.Apple2GCRDef):
        return Geometry(fmt.cyls, fmt.heads, len(tdef.secs), gcr.SECTOR_SIZE,
                        codec=gcr.APPLE2_GCR)
    track = fmt.mk_track(0, 0)
    if track is None:
        return None
    if isinstance(track, amigados.AmigaDOS):
        return Geometry(fmt.cyls, fmt.heads, track.nsec, 512, amiga=True)
    sizes = {len(s.dam.data) for s in track.sectors}
    if len(sizes) != 1:
        return None
    return Geometry(fmt.cyls, fmt.heads, len(track.sectors), sizes.pop())


def match_geometry(geom: Geometry) -> Optional[str]:
    """Name of the supported format matching ``geom`` exactly, if any."""
    if geom.codec == gcr.C64_GCR:
        if geom.heads == 2 and geom.cyls <= 35:
            return 'commodore.1571'
        if geom.heads == 1 and geom.cyls <= 40:
            return 'commodore.1541'
        return None
    if geom.codec == gcr.APPLE2_GCR:
        if geom.heads == 1 and geom.cyls <= 35 and geom.nsec == 16:
            return 'apple2.appledos.140'
        return None
    for name in supported_formats():
        other = _format_geometry(name)
        if other is None:
            continue
        if (other.cyls, other.heads, other.nsec, other.secsz, other.codec) == \
           (geom.cyls, geom.heads, geom.nsec, geom.secsz, geom.codec):
            return name
    return None


def _bpb_geometry(dat: bytes) -> Optional[Geometry]:
    """Geometry from a DOS BIOS Parameter Block, if the boot sector has one."""
    if len(dat) < 512:
        return None
    bps, = struct.unpack('<H', dat[11:13])
    total, = struct.unpack('<H', dat[19:21])
    spt, heads = struct.unpack('<HH', dat[24:28])
    if bps not in (128, 256, 512, 1024) or spt == 0 or heads not in (1, 2):
        return None
    if total == 0 or total * bps != len(dat) or total % (spt * heads):
        return None
    return Geometry(total // (spt * heads), heads, spt, bps)


def _flux_extent(image) -> Optional[Tuple[int, int]]:
    """(cylinders, heads) a flux container holds, found by probing for tracks.

    Flux readers do not agree on how to list their tracks, and the KryoFlux
    one cannot list them at all: it goes looking for a file per track.
    """
    top = next((cyl for cyl in reversed(range(PROBE_CYLS))
                if image.get_track(cyl, 0) is not None
                or image.get_track(cyl, 1) is not None), None)
    if top is None:
        return None
    return top + 1, 2 if image.get_track(0, 1) is not None else 1


def _probe_gcr_flux(image, path: Path, cyls: int, heads: int,
                    pll: Optional[PLL]) -> Optional[Geometry]:
    """Probe the first cylinders for Commodore 1541/1571 or Apple II GCR."""
    from diskstack.candidates import SourceInfo, _cue_flux

    limit = min(SCAN_CYLS, cyls)
    # Commodore 1541/1571: zone 0 on cylinders 0-16 is 3.25 us, 21 sectors.
    for cyl in range(limit):
        flux = image.get_track(cyl, 0)
        if flux is None:
            continue
        cued = _cue_flux(flux, 1)
        raw = PLLTrack(time_per_rev=gcr.C64_TIME_PER_REV, clock=3.25e-6,
                       data=cued, pll=pll,
                       lowpass_thresh=gcr.C64_LOWPASS_THRESH)
        info = SourceInfo(path=path, kind='probe')
        if list(gcr.decode_c64_track(raw, cyl, 0, 21, path, info)):
            actual_heads = 1
            if heads == 2:
                for h1_cyl in range(limit):
                    h1_flux = image.get_track(h1_cyl, 1)
                    if h1_flux is None:
                        continue
                    h1_raw = PLLTrack(
                        time_per_rev=gcr.C64_TIME_PER_REV, clock=3.25e-6,
                        data=_cue_flux(h1_flux, 1), pll=pll,
                        lowpass_thresh=gcr.C64_LOWPASS_THRESH)
                    h1_info = SourceInfo(path=path, kind='probe')
                    if list(gcr.decode_c64_track(
                            h1_raw, h1_cyl, 1, 21, path, h1_info)):
                        actual_heads = 2
                        break
            return Geometry(cyls, actual_heads, 21, gcr.SECTOR_SIZE,
                            codec=gcr.C64_GCR)

    # Apple II 16-sector 6-and-2 GCR: 3.92 us, 16 sectors, single-sided.
    for cyl in range(limit):
        flux = image.get_track(cyl, 0)
        if flux is None:
            continue
        cued = _cue_flux(flux, 1)
        raw = PLLTrack(time_per_rev=gcr.APPLE2_TIME_PER_REV, clock=3.92e-6,
                       data=cued, pll=pll,
                       lowpass_thresh=gcr.APPLE2_LOWPASS_THRESH)
        info = SourceInfo(path=path, kind='probe')
        if list(gcr.decode_apple2_track(raw, cyl, 0, 16, path, info)):
            return Geometry(cyls, 1, 16, gcr.SECTOR_SIZE,
                            codec=gcr.APPLE2_GCR)

    return None


def _scan_flux_geometry(path: Path, pll: Optional[PLL]) -> Optional[Geometry]:
    """Decode the first few cylinders of a flux capture to see what is there.

    A track with a damaged sector reports one sector fewer than the disk
    really has, which would pick a smaller format, so several tracks are
    scanned and the fullest one wins.
    """
    reader, _ = READERS[path.suffix.lower()]
    image = reader.from_file(str(path), None, {})
    extent = _flux_extent(image)
    if extent is None:
        return None
    cyls, heads = extent

    scan_fmt = gw_codec.get_diskdef('ibm.scan')
    best = None
    for cyl in range(min(SCAN_CYLS, cyls)):
        for head in range(heads):
            flux = image.get_track(cyl, head)
            if flux is None:
                continue
            track = scan_fmt.mk_track(cyl, head)
            track.decode_flux(flux)
            inner = track.track
            sizes = {len(s.dam.data) for s in inner.sectors}
            if inner.sectors and len(sizes) == 1:
                geom = Geometry(cyls, heads, len(inner.sectors), sizes.pop())
                if best is None or geom.nsec > best.nsec:
                    best = geom
            elif best is None:
                # No IBM sectors: try AmigaDOS, which uses a different sync.
                for cls in (amigados.AmigaDOS_DD, amigados.AmigaDOS_HD):
                    proto = cls(cyl, head)
                    proto.decode_flux(flux, pll)
                    if proto.nr_missing() < proto.nsec:
                        return Geometry(cyls, heads, proto.nsec, 512,
                                        amiga=True)
    if best is not None:
        return best
    return _probe_gcr_flux(image, path, cyls, heads, pll)


def _imd_geometry(path: Path) -> Optional[Geometry]:
    image = IMD.from_file(str(path), None, {})
    if not image.to_track:
        return None
    cyls = max(c for c, _ in image.to_track) + 1
    heads = max(h for _, h in image.to_track) + 1
    track = image.to_track[min(image.to_track)]
    sizes = {len(s.dam.data) for s in track.sectors}
    if len(sizes) != 1:
        return None
    return Geometry(cyls, heads, len(track.sectors), sizes.pop())


def _detect_gcr_flat(kind: str, size: int) -> Optional[str]:
    """Match a GCR flat image's extension and standard byte length."""
    if kind == 'd64' and size in (
            D64_35_SIZE, D64_35_ERR_SIZE, D64_40_SIZE, D64_40_ERR_SIZE):
        return 'commodore.1541'
    if kind == 'd71' and size in (D71_SIZE, D71_ERR_SIZE):
        return 'commodore.1571'
    if kind in ('do', 'dsk') and size == APPLE2_140_SIZE:
        return 'apple2.appledos.140'
    if kind == 'po' and size == APPLE2_140_SIZE:
        return 'apple2.prodos.140'
    return None


def detect_format(paths: Sequence[Path],
                  pll: Optional[PLL] = None) -> Tuple[str, str]:
    """Guess the disk format from the inputs.

    Returns ``(format_name, how_it_was_detected)``.  Sector images go first:
    their size and boot sector say the geometry outright, where a flux capture
    has to be decoded to find out.
    """
    ordered = sorted(paths, key=is_flux)
    tried = []
    for path in ordered:
        kind = READERS.get(path.suffix.lower(), (None, None))[1]
        try:
            if kind in FLAT_KINDS:
                size = path.stat().st_size
                if kind in GCR_KINDS:
                    name = _detect_gcr_flat(kind, size)
                    if name is not None:
                        return name, f'{path.name} size ({size} bytes)'
                    tried.append(f'{path.name}: {size} bytes matches no format')
                    continue
                # An ADF is pure sector data, with no boot sector to read.
                geom = (None if kind == 'adf'
                        else _bpb_geometry(path.read_bytes()))
                if geom is not None and (name := match_geometry(geom)):
                    return name, f'{path.name} boot sector ({geom})'
                if size in SIZE_FORMATS:
                    return SIZE_FORMATS[size], f'{path.name} size ({size} bytes)'
                tried.append(f'{path.name}: {size} bytes matches no format')
                continue
            if kind == 'imd':
                geom = _imd_geometry(path)
            elif kind in FLUX_KINDS:
                geom = _scan_flux_geometry(path, pll)
            else:
                continue
        except (gw_error.Fatal, OSError, struct.error) as exc:
            tried.append(f'{path.name}: {exc}')
            continue
        if geom is None:
            tried.append(f'{path.name}: no sectors decoded on its first cylinders')
            continue
        name = match_geometry(geom)
        if name is not None:
            return name, f'{path.name} ({geom})'
        tried.append(f'{path.name}: {geom} matches no supported format')

    detail = '\n  '.join(tried) if tried else 'no usable inputs'
    raise DiskStackError(
        'Could not work out the disk format automatically:\n  ' + detail
        + '\nPass --format explicitly, e.g. --format ibm.720.\nSupported: '
        + ', '.join(supported_formats()))


def kind_of(path: Path) -> Optional[str]:
    """Which reader this extension maps to, or None if diskstack has none."""
    return READERS.get(path.suffix.lower(), (None, None))[1]


def is_flux(path: Path) -> bool:
    """True if this input has to be decoded rather than simply read."""
    return kind_of(path) in FLUX_KINDS


def input_files(path: Path, kind: str) -> List[Path]:
    """Every file one input is made of. A KryoFlux input names one of a set.

    The set is enumerated the way the reader opens it, one name per track, so
    a second capture sitting in the same directory is not part of this one.
    """
    if kind != 'kryoflux':
        return [path]
    base = KryoFlux(str(path), None).basename
    return [f for f in (Path(f'{base}{cyl:02d}.{head}.raw')
                        for cyl in range(PROBE_CYLS) for head in (0, 1))
            if f.exists()]


def input_size(path: Path, kind: str) -> int:
    """Bytes an input occupies, the whole stream set for a KryoFlux one."""
    return sum(f.stat().st_size for f in input_files(path, kind))


def check_readable(path: Path) -> str:
    """Kind of input this is, rejecting one diskstack cannot open at all.

    Called for every input before any of them is decoded, so a typo in the
    last filename does not cost a capture's worth of decoding first.
    """
    if not path.exists():
        raise DiskStackError(f'{path}: no such file')
    if path.is_dir():
        raise DiskStackError(f'{path}: is a directory, not a disk image')
    entry = READERS.get(path.suffix.lower())
    if entry is None:
        raise DiskStackError(
            f'{path}: unrecognised extension. diskstack reads '
            + ', '.join(sorted(READERS)))
    if entry[1] == 'kryoflux':
        # The name is how the reader finds the rest of the set, so it is part
        # of the input rather than a detail of this one file.
        try:
            KryoFlux(str(path), None)
        except gw_error.Fatal as exc:
            raise DiskStackError(
                f'{path}: a KryoFlux input is named for one track of a set, '
                f'like track00.0.raw. Name any one of them and diskstack '
                f'reads the rest of the set from the same directory.') from exc
    return entry[1]


def open_image(path: Path, fmt: gw_codec.DiskDef):
    """Open one input file, returning ``(image, kind)``."""
    kind = check_readable(path)
    cls = READERS[path.suffix.lower()][0]
    if fmt is not None and is_gcr_format(fmt) and kind not in FLUX_KINDS:
        if kind in ('adf', 'imd'):
            raise DiskStackError(
                f'{path}: .{kind} cannot be opened with a GCR disk format')
        cls = GCRImage
    try:
        return cls.from_file(str(path), fmt, {}), kind
    except DiskStackError:
        raise
    except gw_error.Fatal as exc:
        raise DiskStackError(f'{path}: {exc}') from exc
    except (struct.error, IndexError) as exc:
        raise DiskStackError(f'{path}: truncated or corrupt {kind} file '
                             f'({exc})') from exc
    except OSError as exc:
        raise DiskStackError(f'{path}: {exc.strerror or exc}') from exc


def fill_track(track, data: Dict[int, bytes], bad: Iterable[int]):
    """Put merged sector payloads into a freshly-made track object."""
    bad = set(bad)
    if isinstance(track, amigados.AmigaDOS):
        track.map = list(range(track.nsec))
        for sec_id in range(track.nsec):
            payload = data.get(sec_id)
            if payload is not None:
                track.sector[sec_id] = bytes(16), payload
        return track
    for sec in track.sectors:
        payload = data.get(sec.idam.r)
        if payload is None:
            continue
        sec.dam.data = payload
        # IMD carries a per-sector error flag and writes it from dam.crc, so
        # an unresolved sector survives a round trip through .imd.
        bad_crc = 0xffff if sec.idam.r in bad else 0
        sec.crc = sec.idam.crc = sec.dam.crc = bad_crc
    return track


def check_writable(path: Path) -> None:
    """Reject an output path now rather than after decoding every input."""
    if path.suffix.lower() not in WRITERS:
        raise DiskStackError(
            f'{path}: cannot write that format. diskstack writes '
            + ', '.join(sorted(WRITERS)))
    if path.parent and not path.parent.exists():
        raise DiskStackError(f'{path.parent}: output directory does not exist')


def check_output_format(path: Path, fmt: gw_codec.DiskDef) -> None:
    """Reject output container/format mismatches before decoding flux."""
    kind = path.suffix.lower().lstrip('.')
    if kind in GCR_KINDS:
        _validate_gcr_extension(path, kind, fmt)
    elif is_gcr_format(fmt) and kind in ('adf', 'imd'):
        raise DiskStackError(
            f'{path}: cannot write a GCR format to .{kind}')


def _write_gcr_image(path: Path, fmt: gw_codec.DiskDef,
                     data: Dict[Tuple[int, int], Dict[int, bytes]]) -> None:
    """Write a pure-Python flat GCR sector image (.d64/.d71/.do/.po/.dsk)."""
    check_output_format(path, fmt)
    kind = path.suffix.lower().lstrip('.')
    tracks = fmt.tracks
    if kind == 'd71' or (
            fmt.heads == 2
            and isinstance(fmt.track_map.get((0, 0)), c64_gcr.C64GCRDef)):
        order = [(c, h) for h in tracks.heads for c in tracks.cyls]
    else:
        order = [(c, h) for c in tracks.cyls for h in tracks.heads]
    # Standard 1541 .d64 images are 35 tracks (174,848 bytes) unless tracks
    # 35-39 actually hold sector data (40-track 196,608-byte image).
    if (isinstance(fmt.track_map.get((0, 0)), c64_gcr.C64GCRDef)
            and fmt.heads == 1 and fmt.cyls > 35):
        has_ext = any(c >= 35 and bool(secs) for (c, _), secs in data.items())
        if not has_ext:
            order = [(c, h) for c, h in order if c < 35]
    filler = make_filler(gcr.SECTOR_SIZE)
    out = bytearray()
    for cyl, head in order:
        tdef = fmt.track_map.get((cyl, head))
        if tdef is None:
            continue
        _, sec_order = gcr_track_spec(tdef)
        t_data = data.get((cyl, head), {})
        for sec_id in sec_order:
            payload = t_data.get(sec_id)
            out += filler if payload is None else payload
    path.write_bytes(bytes(out))


def write_image(path: Path, fmt: gw_codec.DiskDef,
                data: Dict[Tuple[int, int], Dict[int, bytes]],
                bad: Dict[Tuple[int, int], Iterable[int]]) -> None:
    """Write the merged sectors out as a sector image."""
    check_writable(path)
    cls = WRITERS[path.suffix.lower()]
    if cls is GCRImage or is_gcr_format(fmt):
        try:
            _write_gcr_image(path, fmt, data)
        except DiskStackError:
            raise
        except OSError as exc:
            raise DiskStackError(f'{path}: {exc.strerror or exc}') from exc
        return
    try:
        with cls.to_file(str(path), fmt, False, {}) as out:
            for cyl, head in [(t.cyl, t.head) for t in fmt.tracks]:
                track = fmt.mk_track(cyl, head)
                if track is None:
                    continue
                fill_track(track, data.get((cyl, head), {}),
                           bad.get((cyl, head), ()))
                out.emit_track(cyl, head, track)
    except gw_error.Fatal as exc:
        raise DiskStackError(f'{path}: {exc}') from exc
    except OSError as exc:
        raise DiskStackError(f'{path}: {exc.strerror or exc}') from exc


__all__ = ['GCRImage', 'GCRTrack', 'Geometry', 'check_output_format',
           'check_readable', 'check_writable', 'detect_format',
           'expected_image_size', 'fill_track', 'gcr_track_spec', 'get_format',
           'ibm', 'input_files', 'input_size', 'is_flux', 'is_gcr_format',
           'kind_of', 'match_geometry', 'open_image', 'supported_formats',
           'write_image']
