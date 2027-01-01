# diskstack progress

Version 2.1.0, standalone Rust binary (`edition = "2021"`, MSRV `1.85`). Nothing is in flight.

## State

All v1.0, v1.1 (soft-decision flux LLR pooling), v1.2 (GCR recovery), v2.0 (native Rust port), and v2.1 (Applesauce `.a2r` v2/v3 input, `--d64-errors` tail output, cache guard test repair) features are built and running:

* `src/containers/a2r.rs` - zero-dependency native Rust Applesauce `.a2r` reader (`A2R2` `STRM` at 125 ns / 8 MHz and `A2R3` `RWCP` defaulting to 62,500 ps / 16 MHz with `0x43` capture blocks and `0x58` end marker), supporting `0xFF` tick overflows, quarter-track and double-sided location mapping, unknown chunk and non-timing capture skipping, pre-index lead-in trimming, and multi-capture revolution appending. Includes `A2rWriter` for test fixtures.
* `src/containers/scp.rs`, `src/containers/kryoflux.rs`, `src/containers/hfe.rs`, `src/containers/imd.rs` - SuperCard Pro, KryoFlux stream set, HFE v1/v3, and ImageDisk container readers (plus IMD writer).
* `src/codecs/gcr.rs`, `src/codecs/ibm.rs`, `src/codecs/amiga.rs` - native Rust Commodore 1541/1571 5-to-4 GCR, Apple II 16-sector 6-and-2 GCR, IBM FM/MFM, and AmigaDOS MFM codecs.
* `src/formats.rs` - 18 supported disk formats, auto-detection across flat images and all flux containers (`.scp`, `.raw`, `.hfe`, `.a2r`), `.d64`/`.d71` VICE error-byte tail reading and opt-in `--d64-errors` writing (`683`, `768`, and `1,366` bytes), and shared `path_ext` / `check_d64_errors` helpers.
* `src/stack.rs` - byte-wise voting (`majority`, `per_source_majority`, `cross_check`), raw 343-byte Apple II nibble voting, GCR narrow-checksum guards, soft-decision flux LLR pooling and bounded erasure decoding for IBM/Amiga, and `bad_sectors()` / `missing_sectors()` backed by `sectors_where`.
* `src/cache.rs` - `.diskstack-cache` v3 binary cache (`DSKC` magic, JSON metadata, zlib-compressed records with `MAX_FLUX_BIT_LENGTH` guard).
* `src/cli.rs`, `src/candidates.rs`, `src/report.rs`, `src/flux.rs`, `src/soft_flux.rs`, `src/bits.rs`, `src/filler.rs` - CLI (including `--d64-errors`), Rayon parallel track decoding, JSON report schema 1, `gw read --tracks=` retry commands, PLL, and filler handling.

## Verified working

Run on this machine in v2.1.0:

* `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --locked` (3 unit tests and 9 integration tests).
* Integration test `a2r_v2_v3_recovery_mixed_stacking_d64_errors_and_malformed` covers malformed A2R rejection, A2R2 + A2R3 Apple II `.do` / `.po` recovery, mixed `.a2r` + `.scp` Commodore 1541 stacking, `--d64-errors` 683/768/1,366-byte tail round-trip and re-ingestion, and CLI rejection on `.img`/`.do`/`.adf`.
* Repaired `bad_flux` cache regression test writes a real `DSKC` v3 header and JSON metadata blob, confirming `bit_length = 999_999` is rejected while its `bit_length = 64` twin loads.
* Clone check (`difflib` across container, stack, formats, and CLI functions): `check_d64_errors` vs `check_output_format` dropped to `0.560` after extracting `formats::path_ext`. Only the standard 5-line `from_file` constructor matches neighboring container modules.

## Concrete next steps (future enhancements)

* **Real-hardware GCR and A2R flux validation:** gather real deteriorated 1541/1571 and Apple II `.scp`/`.a2r` captures from users to validate PLL defaults, real-world `index_signals` edge cases, and 0-bit sync slips beyond synthetic damage.
* **`.g64` / `.nib` / `.woz` container support:** read and/or emit bitcell-level GCR containers (`.g64` for Commodore, `.nib`/`.woz` for Apple II) for disks that cannot be represented in flat sector images.
* **Apple II 13-sector (5-and-3 GCR) and Macintosh variable-speed GCR:** extend `src/codecs/gcr.rs` for DOS 3.2 13-sector disks and Mac 400K/800K CLV GCR tracks.
