# Changelog

## 2.1.0 - 2027-01-01

- Added a zero-dependency native Rust Applesauce `.a2r` flux container reader
  (`src/containers/a2r.rs`) supporting `A2R2` (`INFO` + `STRM` at 125 ns /
  8 MHz) and `A2R3` (`INFO` + `RWCP` with 16-byte header, picosecond resolution
  defaulting to 62,500 ps / 16 MHz, `0x43` `'C'` capture blocks, and `0x58`
  `'X'` end marker).
- Handled `0xFF` flux tick overflow runs, skipped unknown chunks and
  non-timing captures, ignored fractional quarter-tracks on drive type 1,
  trimmed pre-index lead-in from `index_signals`, and appended repeated
  captures of the same `(cyl, head)` as additional revolutions across Apple II,
  Commodore, IBM, and Amiga formats.
- Added `--d64-errors` to append standard VICE 1541/1571 error-byte tables
  (683 bytes for 35-track `.d64`, 768 bytes for 40-track `.d64`, and 1,366
  bytes for `.d71`: `0x01` clean or recovered, `0x05` unresolved, `0x02`
  missing), rejecting non-`.d64`/`.d71` outputs upfront before decoding.
- Repaired the `bad_flux` cache regression test in `tests/integration.rs` to
  use the real `DSKC` v3 header format (plus a valid `bit_length = 64` twin)
  so the `MAX_FLUX_BIT_LENGTH` guard in `src/cache.rs` is exercised.
- Extracted `formats::path_ext` and `StackResult::sectors_where` to share
  extension parsing and sector filtering logic.

## 2.0.0 - 2026-12-28

- Ported diskstack from Python to a standalone Rust binary (`edition = "2021"`,
  MSRV `1.85`) with zero runtime dependencies and native Rayon multi-threaded
  track decoding.
- Preserved byte-for-byte parity across all 18 supported disk formats (IBM
  FM/MFM, AmigaDOS MFM, Commodore 1541/1571 GCR, Apple II 16-sector GCR),
  all flux and sector containers (`.scp`, KryoFlux `.raw`, `.hfe` v1/v3,
  `.imd`, `.img`/`.ima`/`.st`, `.adf`, `.d64`, `.d71`, `.do`, `.po`, `.dsk`),
  byte-wise voting, soft-decision flux LLR pooling and bounded erasure
  decoding, `.diskstack-cache` v3 format, JSON report schema v1, stdout
  tables, `gw read` trackspecs, and exit codes.
- Replaced Python packaging and CI/release workflows with cross-platform Rust
  CI (`ubuntu-latest`, `macos-latest`, `windows-latest`) and GitHub Release
  binary builds (`diskstack.exe`, `diskstack-linux-x86_64`,
  `diskstack-macos-aarch64`, `SHA256SUMS.txt`). PyPI remains frozen at `1.2.0`.

## 1.2.0 - 2026-12-25

- Adds pure-Python GCR multi-dump recovery for Commodore 1541/1571 (`.d64`,
  `.d71`) and Apple II 16-sector DOS 3.3 / ProDOS / physical-order (`.do`,
  `.po`, `.dsk`) disks with no C-extension dependency (`diskstack/gcr.py`).
- Implements Commodore 1541/1571 5-to-4 GCR (`encode_c64_gcr`, `decode_c64_gcr`)
  and Apple II 6-and-2 GCR + 4-and-4 headers (`encode_apple2_sector`,
  `decode_apple2_sector`) matching Greaseweazle's C codecs bit-for-bit, across
  all four Commodore speed zones (3.25/3.50/3.75/4.00 us) and Apple II 3.92 us
  tracks.
- Preserves raw 343-byte 6-and-2 disk nibble streams per Apple II flux attempt
  so multi-dump voting runs on raw nibbles before differential XOR integration
  (cache format bumped to version 3 with 16-bit check lengths).
- Adds narrow-checksum false-positive guards for GCR codecs (`c64.gcr` 8-bit
  XOR, `apple2.gcr` 6-bit XOR): disables `soft_flux` and `soft_flux_erasure`
  bit-flipping on GCR and requires >=2 agreeing independent `(source, rev)`
  reads on voted recoveries.
- Supports `commodore.1541`, `commodore.1571`, `apple2.appledos.140`,
  `apple2.prodos.140`, and `apple2.nofs.140` with auto-detection from both flat
  images (including 35-track and 40-track `.d64` with optional error-byte tail,
  and sequential `.d71`) and raw flux captures, plus truncated-image and
  `-=[BAD SECTOR]=-` filler handling.

## 1.1.0 - 2026-12-20

- Adds soft-decision flux-transition LLR pulse pooling (`soft_stack_sector()`)
  as a fallback for sectors that stay unresolved after byte-wise voting when
  two or more distinct flux revolutions share valid IDAM/DAM timing anchors.
- Aligns inter-pulse flux deltas across revolutions using the PLL's local
  bitcell period, tracks per-revolution phase drift and bitcell slips, pools
  weighted timing densities into a denoised synthetic flux track for
  `PLLTrack`, and accepts the sector only when `verify_sector()` passes the
  on-disk CRC or checksum (`method: "soft_flux"`).
- Adds bounded erasure-list bit-flip decoding over at most 4 lowest-confidence
  data bitcells (`method: "soft_flux_erasure"`), gated on `verify_sector()`
  and low total uncertainty to prevent false positives on noisy tracks.
- Records bitcell LLR `confidence` metrics in `diskstack-report.json` for
  sectors recovered by soft-flux pooling (null otherwise) and preserves failed
  sector flux windows in `.diskstack-cache` (cache format version 2).

## 1.0.1 - 2026-09-27

Documentation and tests only. Nothing in the package changed behaviour.

- The README documents the `reread` block of `diskstack-report.json`: the
  `--tracks=` specs and the full `gw read` lines, how several heads get
  numbered capture names, and that contested sectors are never in it.
- The README no longer says to install from GitHub until the PyPI upload
  lands. 1.0.0 is on PyPI, and this release puts the current README there.
- A test covers the loop the README leads with: a three-track SCP holding
  only the bad tracks stacks with two full captures and finishes the disk
  byte for byte.

## 1.0.0 - 2026-09-12

First release.

- Merges two or more dumps of one floppy disk into a single sector image.
- Reads flux (`.scp`, KryoFlux `.raw` streams, `.hfe`) and sector images
  (`.img`, `.ima`, `.st`, `.adf`, `.imd`), in any mix.
- Decodes every revolution of every flux capture, not just the first two.
- Groups read attempts by the decoded `(cylinder, head, sector id)`, so
  captures with different index phases and motor speeds still line up.
- Three tiers per sector: a passing CRC wins, else the attempts are rebuilt
  into candidate payloads that have to satisfy a check value off the disk,
  else unresolved.
- Three reconstruction routes, reported per sector as `method`: a byte-wise
  majority, a majority of one payload per input file so a capture with more
  revolutions cannot outvote the rest, and each read on its own, which
  recovers a sector whose CRC bytes rather than payload were damaged.
- Treats Greaseweazle's `-=[BAD SECTOR]=-` filler as a failed read.
- Prints a `gw read --tracks=` command naming only the tracks still unresolved.
- Writes `diskstack-report.json` with per-sector provenance, schema 1.
- IBM FM/MFM and AmigaDOS MFM formats, auto-detected.
- Decodes flux one track per core, `-j/--jobs` to change it, falling back to a
  single process if the worker pool cannot start.
- Flags a sector as unstable when one capture read it two different ways across
  its own revolutions, and says so beside the re-read command, because weak
  bits do not settle down however many more passes you make.
- Refuses to write the merged image or the report over one of the inputs.
- Warns when a sector image is not the size the chosen format implies, since
  the extra sectors get ignored and a missing tail counts as unread.
- Takes only the sectors a truncated `.img` or `.adf` actually holds. The
  readers pad a short image to the format length and mark what they invented
  CRC-clean, which would otherwise win the merge with zeroes.
- Rejects an output path it cannot write before reading any input rather than
  after decoding all of them.
- Calls a sector verified only when some read of it satisfied a check value off
  the disk, and ends a merge of sector images by saying nothing confirmed them
  instead of claiming a CRC did.
- Flags a sector contested when two dumps both read it cleanly and disagreed,
  keeps the best-ranked dump's copy, and names those sectors on stdout, since
  nothing in a sector image can arbitrate between them.
- Applies a repeated `--pll` to every flux container. KryoFlux streams and HFE
  images previously took the first setting and ignored the rest.
- Refuses a report path equal to the merged image.
- Counts a KryoFlux input as the whole stream set rather than the single file
  named on the command line.
- Compares each run against the report it replaces and says how many sectors
  the new capture recovered, or that nothing moved, which is the loop's stop
  condition. Also in the report as `since_last_report`.
- Stops calling a sector unstable when a repeated `--pll` read one revolution
  two ways. Weak bits are revolutions disagreeing with each other, not two
  decodes of the same revolution.
- Rejects an input it cannot open, including a KryoFlux name that does not fit
  the per-track pattern, before decoding any of the others.
- Measures a KryoFlux set by the track files the reader will open, so a second
  capture sitting in the same directory is not counted in.
- Keeps decoded flux and the detected format in `.diskstack-cache` beside the
  output, so adding a capture to the stack only decodes the new one. Three
  captures of a 360K disk go from 6.5 seconds to 0.4 on a repeat run.
  `--cache DIR` moves it, `--no-cache` turns it off, and every input says in
  the report whether it was decoded or reused.
