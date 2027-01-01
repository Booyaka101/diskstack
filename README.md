<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/banner-light.svg">
    <img alt="diskstack: Merge floppy dumps sector by sector, recover bad reads, and emit exact gw read retry commands." src=".github/assets/banner-light.svg" width="100%">
  </picture>
</p>

<p align="center">
  <a href="#quick-start"><picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/btn-1-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/btn-1-light.svg">
    <img alt="Quick Start" src=".github/assets/btn-1-light.svg" height="34">
  </picture></a>
  <a href="#how-it-decides"><picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/btn-2-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/btn-2-light.svg">
    <img alt="How it decides" src=".github/assets/btn-2-light.svg" height="34">
  </picture></a>
  <a href="https://github.com/Booyaka101/diskstack/releases"><picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/btn-3-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/btn-3-light.svg">
    <img alt="GitHub Releases" src=".github/assets/btn-3-light.svg" height="34">
  </picture></a>
</p>

<p align="center">
  <a href="https://github.com/Booyaka101/diskstack/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/Booyaka101/diskstack/ci.yml?branch=main&amp;style=flat-square&amp;label=CI&amp;labelColor=181816&amp;color=1f6f4a"></a>
  <a href="https://github.com/Booyaka101/diskstack/releases"><img alt="GitHub Release" src="https://img.shields.io/github/v/release/Booyaka101/diskstack?style=flat-square&amp;label=RELEASE&amp;labelColor=181816&amp;color=c24d2c"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/Booyaka101/diskstack?style=flat-square&amp;label=LICENSE&amp;labelColor=181816&amp;color=5c5a54"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a>&nbsp;&middot;&nbsp;<a href="#pipeline">Pipeline</a>&nbsp;&middot;&nbsp;<a href="#how-it-decides">How It Decides</a>&nbsp;&middot;&nbsp;<a href="#telemetry">Telemetry</a>&nbsp;&middot;&nbsp;<a href="#reference">Reference</a>
</p>

Merge several dumps of one floppy disk into the best possible image, and get told exactly what is still missing. Read the disk twice, stack the dumps, and diskstack hands back a Greaseweazle command that re-reads only the tracks that are still bad.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/demo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/demo-light.svg">
    <img alt="diskstack terminal replay showing a two-pass floppy recovery loop" src=".github/assets/demo-light.svg" width="100%">
  </picture>
</p>

The loop in that replay re-reads three tracks instead of eighty, so the drive spends seconds on the media rather than minutes. Repeat until the unresolved count reaches zero or stops moving. diskstack reads the report it is about to overwrite, so it tells you whether the new capture recovered sectors or changed nothing. It also keeps the decoded flux in `.diskstack-cache`, so repeat runs only decode captures you just added. The full session is in [examples/console-session.txt](examples/console-session.txt) and the report it wrote is in [examples/diskstack-report.json](examples/diskstack-report.json).

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg">
    <img alt="" src=".github/assets/divider-light.svg" width="100%">
  </picture>
</p>

## Quick Start

Download a standalone binary from [GitHub Releases](https://github.com/Booyaka101/diskstack/releases) (`diskstack.exe`, `diskstack-linux-x86_64`, or `diskstack-macos-aarch64`, verified against `SHA256SUMS.txt`), or build from source with Rust 1.85 or newer:

```sh
cargo install --path .
```

> **Note on PyPI:** The legacy Python package on PyPI is frozen at `1.2.0`. Starting with `2.0.0`, diskstack is a single standalone Rust binary with zero runtime dependencies, distributed via GitHub Releases and Cargo.

No hardware, no network, no runtime interpreter, no configuration.

```sh
diskstack disk_a.scp disk_b.scp disk_c.img -o merged.img
```

Inputs are two or more dumps of the same disk, in any mix of:

| what | extensions |
| --- | --- |
| flux | `.scp` (SuperCard Pro), `.raw` (KryoFlux streams), `.hfe` (HxC), `.a2r` (Applesauce v2/v3) |
| sector images | `.img`, `.ima`, `.st`, `.adf`, `.imd`, `.d64`, `.d71`, `.do`, `.po`, `.dsk` |

For KryoFlux, name any one of the per-track stream files and the rest of the set is picked up from the directory.

Output is a sector image: `.img`, `.ima`, `.st`, `.adf`, `.imd`, `.d64`, `.d71`, `.do`, `.po` or `.dsk`. Flux goes in but never comes out. Along with it you get `diskstack-report.json` next to the image and the track table on stdout.

Formats understood are IBM FM and MFM (PC 160K through 2.88M, Atari ST), AmigaDOS MFM, Commodore 1541/1571 GCR (`commodore.1541`, `commodore.1571`), and Apple II 16-sector GCR (`apple2.appledos.140`, `apple2.prodos.140`, `apple2.nofs.140`), all implemented natively in Rust. `diskstack --list-formats` prints the list. Detection is automatic; `--format ibm.720`, `--format commodore.1541`, or `--format apple2.prodos.140` overrides it.

Exit code `0` means every sector is confirmed and `2` means something is still unresolved, so a retry loop can be scripted.

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg">
    <img alt="" src=".github/assets/divider-light.svg" width="100%">
  </picture>
</p>

## Pipeline

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/pipeline-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/pipeline-light.svg">
    <img alt="diskstack 5-stage recovery pipeline" src=".github/assets/pipeline-light.svg" width="100%">
  </picture>
</p>

## How It Decides

Every sector of every revolution of every input is a separate read attempt. Attempts are grouped by the `(cylinder, head, sector id)` in their ID address mark, never by where they sit in the flux, because two captures of the same disk do not line up: the index phase differs and so does the motor speed.

Per sector, in order:

1. **clean**: an attempt whose own CRC or checksum passes. Taken as is.
2. **recovered by vote**: no attempt passed, so the attempts get recombined into candidate payloads and the first one that satisfies a check value off the disk wins. Three routes are tried, best evidence first:
   - `majority` votes byte by byte across every attempt.
   - `per_source_majority` collapses each input file to one payload first so a capture with more revolutions cannot outvote the files that read the sector correctly.
   - `cross_check` tries each individual read as it stands, which is what recovers a sector whose payload was fine and whose own CRC bytes were the damaged part. The CRC bytes came off the same damaged track, so they get voted on too and the voted check value is tried alongside the ones read. Ties go to the dump that read the rest of the disk best.
   - If byte-wise voting still fails and two or more flux revolutions share valid IDAM/DAM timing anchors, diskstack falls back to `soft_flux`: it aligns the raw inter-pulse flux deltas across revolutions, pools weighted timing densities into per-bitcell log-likelihood ratios, synthesises a denoised flux track for the PLL, and accepts the sector only when its CRC passes.
   - If a few marginal bitcells remain ambiguous across all revolutions, `soft_flux_erasure` tries flipping combinations of at most 4 lowest-confidence data bitcells and accepts only on a passing CRC. The report says which route it was.
3. **unresolved**: the vote still failed. The largest cluster of attempts that agree exactly is written out, the sector is listed in the table, and its track goes into the re-read command.

A sector that is good in any input is never worse in the output. There is a test for that.

Only a handful of reconstructions are tried, deliberately. A CRC16 accepts the wrong payload once in 65536 tries, so every extra candidate thrown at the check value buys recovery at the price of a small chance of confidently writing out garbage. Three routes that each mean something beats a brute-force sweep over the contested bytes.

GCR formats have even narrower per-sector checks: an 8-bit XOR on Commodore 1541/1571 (1-in-256) and a 6-bit differential XOR on Apple II 16-sector disks (1-in-64). On Apple II, a single damaged disk nibble also propagates through every later byte after differential XOR decoding, so diskstack votes on the raw 343-byte 6-and-2 nibble stream before decoding and requires all 343 symbols to be valid 6-and-2 codes. For both GCR codecs, `soft_flux` and `soft_flux_erasure` bit-flipping are disabled, and voted recoveries require at least two independent `(source, rev)` reads agreeing on every voted byte or nibble and on the checksum.

The check value has to come off the disk, which means a stack of only sector images can never reach step 2. `.img`, `.adf`, `.d64`, `.d71`, `.do`, `.po` and `.dsk` files carry data and nothing to verify it with, so identical bytes in two images prove only that both dumps read the same thing. (A `.d64` or `.d71` with an error-byte tail does mark its bad sectors as failed reads, so another dump can replace them.) Mixing in one flux capture is what gives the vote something to check against.

That distinction runs through the whole report. A sector is `verified` when some read of it satisfied a check value off the disk, and a merge of sector images alone never gets that, so the closing line says the sectors came from inputs that carry no check value instead of claiming a CRC confirmed them. A sector is `contested` when two dumps both looked good and held different bytes. Nothing in a sector image can arbitrate that, so diskstack keeps the best-ranked dump's copy, prints which sectors it happened to, and leaves the judgement to you. It is what deliberate weak bits look like, and also what two dumps of two different disks look like.

A sector the merge could not confirm is marked `unstable` if one capture read it two different ways across its own revolutions. That is what weak bits look like, and they are usually deliberate, so more passes over the disk will not settle them. The stdout note says so next to the re-read command. Two `--pll` settings reading one revolution two ways is a different thing, a decode that went marginal rather than a disk that moved, and does not count.

Sectors Greaseweazle filled with `-=[BAD SECTOR]=-` are treated as failed reads, not as data, so a `.img` from an earlier bad session still contributes its good sectors. `--keep-filler` turns that off.

A truncated `.img` or `.adf` contributes only the sectors the file actually holds bytes for. The readers pad a short image out to the format's length and mark every sector they invented as CRC-clean, so without that check a dump that stopped halfway would win the merge with 512 bytes of nothing per sector.

### Pass 1 vs Pass 2

```diff
- $ diskstack disk_a.scp disk_b.scp -o merged.img
- 720 sectors: 714 clean (from 2 files), 6 unresolved
-   cyl 17-19, head 0: sector ids 4,7 still bad
-   gw read retry.scp --tracks=c=17-19:h=0
- exit 2
+ $ gw read disk_c.scp --tracks=c=17-19:h=0
+ $ diskstack disk_a.scp disk_b.scp disk_c.scp -o merged.img
+ 720 sectors: 714 clean (from 3 files), 6 recovered by vote
+ Since the last report: 6 recovered.
+ Every sector confirmed by CRC. Nothing left to re-read.
+ exit 0
```

That second run produced a file byte-identical to the original disk image.

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg">
    <img alt="" src=".github/assets/divider-light.svg" width="100%">
  </picture>
</p>

## Telemetry

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/metrics-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/metrics-light.svg">
    <img alt="Measured telemetry from the ibm.360 three-capture fixture" src=".github/assets/metrics-light.svg" width="100%">
  </picture>
</p>

### Validation, honestly

The three-capture test builds genuine SuperCard Pro flux from a PC floppy image, damages each capture a different way, gives each its own index phase and its own motor speed within 1.5 percent, and asserts the merged output is byte-identical to the original. AmigaDOS, Commodore 1541 across all four speed zones (3.25 to 4.00 us), and Apple II DOS 3.3 / ProDOS get the same real-flux encode, damage, phase/RPM drift, and byte-identical merge treatment. That is a real decode of real flux, but the damage is synthetic. It has not yet been run against dumps of a genuinely deteriorated disk.

If you have a disk that needs several passes, I would like to see the report. Open an issue with the `diskstack-report.json` and what the disk is.

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg">
    <img alt="" src=".github/assets/divider-light.svg" width="100%">
  </picture>
</p>

## Reference

<details>
<summary><strong>CLI Options, PLL Tuning, and Cache</strong></summary>

```
  -o, --output PATH               Merged sector image to write (.img, .ima,
                                  .st, .adf, .imd, .d64, .d71, .do, .po,
                                  .dsk).
  -r, --report PATH               JSON report path  [default: diskstack-
                                  report.json beside the output]
  --no-report                     Do not write the JSON report.
  -f, --format TEXT               Disk format, e.g. ibm.720, amiga.amigados,
                                  commodore.1541, or apple2.appledos.140.
                                  Detected from the inputs when not given.
  --list-formats                  Print the disk formats diskstack understands
                                  and exit.
  --pll SPEC                      Flux PLL settings, e.g.
                                  period=5:phase=60:lowpass=1.5. Repeat to
                                  decode each capture several ways and let the
                                  results compete.
  --revs N                        Use only the first N revolutions of each
                                  flux capture [default: all of them]
  --keep-filler                   Trust sectors written as '-=[BAD SECTOR]=-'
                                  filler instead of treating them as failed
                                  reads.
  --fill-unresolved [best|filler|zero]
                                  What to write for a sector no input
                                  confirmed: its best guess, bad-sector
                                  filler, or zeroes.  [default: best]
  --no-vote                       Skip the byte-wise majority vote; keep only
                                  sectors whose own CRC passes.
  --d64-errors                    Append the VICE 1541/1571 error-byte table
                                  to .d64 or .d71 output images (0x01 OK,
                                  0x05 unresolved, 0x02 missing).
  -j, --jobs N                    Worker threads for decoding flux [default:
                                  one per core, up to 8]
  --cache DIR                     Where to keep decoded flux between runs
                                  [default: .diskstack-cache beside the
                                  output]
  --no-cache                      Decode every flux capture again instead of
                                  reusing the decode a previous run stored.
  --retry-name NAME               Filename used in the printed gw read
                                  command.  [default: retry.scp]
  -q, --quiet                     Print the summary and the re-read command,
                                  no tables.
  -V, --version                   Show the version and exit.
  -h, --help                      Show this message and exit.
```

Decoding flux runs tracks in parallel across a Rayon thread pool (one worker per core up to 8 by default; `--jobs 1` runs single-threaded).

`--pll` is worth knowing about. Repeating it decodes each flux capture several ways, and since two PLL settings disagree about different marginal bitcells, they become independent attempts that the vote can use:

```sh
diskstack a.scp b.scp -o merged.img --pll period=5:phase=60 --pll lowpass=1.5
```

It applies to every flux container, `.scp`, `.raw`, `.hfe` and `.a2r` alike.

Decoded flux is kept in `.diskstack-cache` beside the output, along with the detected disk format, so a re-run only pays for the captures it has not seen. An entry is named for a BLAKE2b hash of the input's bytes and of every setting that changes the decode, which means a fresh dump written over the same filename is a new entry rather than a stale hit, and a capture that moved or was renamed still counts as one it has seen. `--cache DIR` puts it somewhere else, `--no-cache` turns it off, and deleting the directory costs nothing but the next decode. It drops its least recently used entries once it passes 512 MB.

</details>

<details>
<summary><strong>The JSON Report (diskstack-report.json)</strong></summary>

`diskstack-report.json` carries one entry per sector of the disk: its status, how many attempts it got, how many agreed, and which file and revolution each contributing read came from. Plus per-input totals and the re-read trackspecs. `schema` is versioned and starts at 1.

```json
{
  "cyl": 17, "head": 0, "sec_id": 4, "size": 512,
  "status": "unresolved", "attempts": 6, "good": 0, "agreement": 3,
  "discarded": 0, "unstable": false, "contested": false, "verified": false,
  "method": null,
  "confidence": null,
  "sources": [{"path": "capture_a.scp", "rev": 0}]
}
```

`method` names the route that rebuilt a recovered sector and is null for any other status. `confidence` holds bitcell LLR metrics (`mean_llr`, `min_llr`, `low_confidence_bits`, `erasure_flips`, `revolutions_used`) when a sector was recovered by `soft_flux` or `soft_flux_erasure`, and is null otherwise. `discarded` counts attempts thrown away because they decoded to the wrong length for the sector. `verified` and `contested` are the two flags described above, and `totals` counts both across the disk.

`since_last_report` holds the `recovered`, `lost` and `still_bad` counts against the report this run replaced, or null on the first run and whenever the old report covers a different set of sectors. Each input carries `cached`, saying whether its sectors were decoded on this run or reused from an earlier one.

`reread` is what stdout ends with, in a form another tool can use. `tracks` holds Greaseweazle `--tracks=` specs covering every sector still unresolved or missing, and `commands` the full `gw read` lines built from them:

```json
"reread": {
  "tracks": ["c=17-19:h=0"],
  "commands": ["gw read retry.scp --tracks=c=17-19:h=0"]
}
```

Heads whose bad cylinders match share one spec. Otherwise each head gets its own, and the commands number their files off `--retry-name` (`retry1.scp`, `retry2.scp`) so one pass does not overwrite the other. Both lists are empty once nothing is left to re-read. Contested sectors are never in them, because they already read clean and another pass cannot pick a side.

</details>

<details>
<summary><strong>What It Does Not Do</strong></summary>

No Macintosh variable-speed GCR and no Apple II 13-sector (5-and-3) GCR. No writing flux back out. No hardware access, so nothing here talks to a Greaseweazle or a KryoFlux. No copy-protection preservation: this produces sector images, which is the wrong container for weak bits and long tracks. No network calls.

</details>

<details>
<summary><strong>Tests and Development</strong></summary>

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

Everything builds and tests completely offline.

</details>

<details>
<summary><strong>Built on Greaseweazle and License</strong></summary>

The flux PLL, container readers (SCP, KryoFlux, HFE, IMD), and disk geometry tables are ported cleanly to Rust from [Greaseweazle](https://github.com/keirf/greaseweazle), which is public domain under the Unlicense. The `.a2r` v2/v3 reader is implemented natively from the Applesauce A2R specification. See `NOTICE` for attribution and local behavior details.

**License:** MIT. See `LICENSE` and `NOTICE`.

</details>

## Support

If diskstack helps save a floppy dump, you can support development via [GitHub Sponsors](https://github.com/sponsors/Booyaka101).
