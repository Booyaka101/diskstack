# diskstack progress

Version 1.2.0, feature complete. Nothing is in flight.

## State

All v1.0, v1.1 (soft-decision flux LLR pooling), and v1.2 (pure-Python GCR) features are built and running:

* `diskstack/gcr.py` - pure-Python Commodore 1541/1571 5-to-4 GCR (`encode_c64_gcr`, `decode_c64_gcr`, `decode_c64_track`, `encode_c64_master_track`) and Apple II 16-sector 6-and-2 GCR + 4-and-4 headers (`encode_apple2_sector`, `decode_apple2_sector`, `decode_apple2_nibbles`, `extract_apple2_nibbles`, `decode_apple2_track`, `encode_apple2_master_track`) matching Greaseweazle's C codecs bit-for-bit with zero C-extension dependency.
* `diskstack/formats.py` - supports `commodore.1541`, `commodore.1571`, `apple2.appledos.140`, `apple2.prodos.140`, and `apple2.nofs.140` alongside IBM FM/MFM and AmigaDOS MFM; pure-Python `GCRImage` reader/writer for `.d64` (35-track 174,848B, 40-track 196,608B, optional error-byte tail), `.d71` (349,696B sequential two-sided, optional error-byte tail), and `.do`/`.po`/`.dsk` (143,360B with DOS/ProDOS/physical sector skews); auto-detection from flat images and raw GCR flux; fast-fail container/format validation.
* `diskstack/candidates.py` - `C64_GCR` and `APPLE2_GCR` added to `verify_sector()`; raw 343-byte Apple II 6-and-2 nibble streams preserved per attempt on `Candidate.check`; 35-track vs 40-track `commodore.1541` expected-sector handling; truncated image and `-=[BAD SECTOR]=-` filler handling across all flat formats.
* `diskstack/stack.py` - byte-wise voting (`majority`, `per_source_majority`, `cross_check`), soft-decision flux LLR pooling (`soft_flux`, `soft_flux_erasure`) for IBM/Amiga, and raw 343-byte nibble voting + narrow-checksum false-positive guards for GCR (`soft_flux` disabled, >=2 independent `(source, rev)` reads required).
* `diskstack/cache.py` - cache format version 3 with 16-bit check lengths so 343-byte Apple II nibble streams round-trip cleanly through `.diskstack-cache`.
* `diskstack/cli.py`, `diskstack/report.py`, `diskstack/parallel.py`, `diskstack/soft_flux.py`, `diskstack/filler.py` - CLI, JSON report schema 1, `gw read --tracks=` retry commands, parallel track decoding, and bad-sector filler handling.
* `diskstack/_vendor/greaseweazle` - untouched vendored Greaseweazle tree (commit 26690f8).

## Verified working

Run on this machine in v1.2.0:

* Full test suite (`python -m pytest tests -q`) including all 126 existing IBM/Amiga/soft-flux/cache/CLI tests plus 13 new GCR tests in `tests/test_gcr.py`.
* `ruff check .` clean across all product and test modules.
* Real end-to-end CLI merges on synthetic damaged `.scp` flux captures:
  * Commodore 1541 across all 4 speed zones (3.25/3.50/3.75/4.00 us) with phase and +/-1.5% RPM drift: 2 captures exit 2 with `gw read retry.scp --tracks=c=3,18,26,32:h=0`; 3 captures reuse 2 cached decodes, recover all 4 hard sectors by vote, exit 0, and write a byte-identical 174,848-byte `.d64`.
  * Apple II 16-sector (3.92 us, phase and +/-1.5% RPM drift): 3 captures recover 3 differential-XOR-damaged sectors via raw 343-byte nibble voting, exit 0, and write byte-identical 143,360-byte `.do` (DOS 3.3) and `.po` (ProDOS) images with verified distinct sector interleaves.
* Clean wheel build and isolated-venv install check (`pip install` from built wheel, verifying `diskstack --version` == `1.2.0` and `--list-formats` includes all 5 GCR formats).
* Clone check (`difflib` across `diskstack/*.py`): highest pair is `0.490` (`gcr.py:decode_c64_track` vs `gcr.py:decode_apple2_track`), below 0.60 and kept separate because the framing protocols differ.

## Concrete next steps (future enhancements)

* **Real-hardware GCR flux validation:** gather real deteriorated 1541/1571 and Apple II `.scp`/`.a2r` captures from users to validate PLL defaults and real-world 0-bit sync slips beyond synthetic damage.
* **Applesauce `.a2r` flux container input:** wire the vendored A2R reader into `formats.READERS` once real Apple II `.a2r` captures are available to test against (the dominant capture format for Apple II preservationists).
* **`.g64` / `.nib` / `.woz` container support:** read and/or emit bitcell-level GCR containers (`.g64` for Commodore, `.nib`/`.woz` for Apple II) for disks that cannot be represented in flat sector images.
* **Apple II 13-sector (5-and-3 GCR) and Macintosh variable-speed GCR:** extend `diskstack/gcr.py` for DOS 3.2 13-sector disks (`apple2.gcr5a3`) and Mac 400K/800K CLV GCR tracks (`mac.gcr`).
* **Per-sector error-byte emission on `.d64` / `.d71` output:** add an opt-in flag (e.g. `--d64-errors`) to append the standard 683/768/1366-byte error tail marking unresolved sectors with 1541 error code `0x05` for VICE and preservation archives.
