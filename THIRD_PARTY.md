# Third-Party Components and Licences

## Embedded Fonts (`crates/nac-draw/assets/`)

| Font file | Typeface & origin | Licence |
|---|---|---|
| `Questrial-Regular.ttf` | Questrial Regular | SIL Open Font License 1.1 (`crates/nac-draw/assets/Questrial-OFL.txt`) |
| `Dash540.ttf` | Dash 540 — static instance of Science Gothic (weight 540, width 93, contrast 0, slant 0), renamed because of the trademark | SIL Open Font License 1.1 (`crates/nac-draw/assets/ScienceGothic-OFL.txt`) |

## Bundled Unit Runtime (`data/glibc/runtime/`, fetched at build time)

No glibc binaries are checked into this repository. `make glibc` ([`scripts/fetch-glibc.sh`](scripts/fetch-glibc.sh))
downloads pinned Debian 12 (bookworm) `armel` packages from `snapshot.debian.org`, verifies their
SHA-256 checksums against [`scripts/glibc-bookworm-armel.sha256`](scripts/glibc-bookworm-armel.sha256),
and places the runtime bundle in `data/glibc/runtime/` (deployed to `/mnt/mmc_ovip_rw/launcher/glibc/`
alongside this file, `LICENSES/`, the font OFL notices, and the Debian `copyright` files).

| Binary package (Debian 12 `armel`) | Version | Licence | Corresponding source on `snapshot.debian.org` |
|---|---|---|---|
| `libc6` (`ld-linux.so.3`, `libc.so.6`, `libm.so.6`, `libpthread.so.0`, `libdl.so.2`, `librt.so.1`, `libresolv.so.2`) | `2.36-9+deb12u10` | GNU LGPL v2.1 or later (`LICENSES/LGPL-2.1.txt`, `LICENSES/libc6.copyright`) | https://snapshot.debian.org/archive/debian/20250601T000000Z/pool/main/g/glibc/glibc_2.36-9+deb12u10.dsc |
| `libc6-dev` (`Scrt1.o`, `libc_nonshared.a` statically linked into the dashboards and Drive-in) | `2.36-9+deb12u10` | GNU LGPL v2.1 or later with the FSF unlimited linking exception in glibc's `sysdeps/arm/start.S` and `csu/elf-init.c` (`LICENSES/LGPL-2.1.txt`) | https://snapshot.debian.org/archive/debian/20250601T000000Z/pool/main/g/glibc/glibc_2.36-9+deb12u10.dsc |
| `libgcc-s1` (`libgcc_s.so.1`, copyright from `gcc-12-base`) | `12.2.0-14+deb12u1` | GNU GPL v3.0 (`LICENSES/GPL-3.0.txt`) with GCC Runtime Library Exception 3.1 (`LICENSES/GCC-EXCEPTION-3.1.txt`, `LICENSES/libgcc-s1.copyright`) | https://snapshot.debian.org/archive/debian/20250601T000000Z/pool/main/g/gcc-12/gcc-12_12.2.0-14+deb12u1.dsc |

**Release distribution requirement:** Any binary release that distributes `data/glibc/runtime/` must
accompany the release with the corresponding Debian source packages for `glibc` (`2.36-9+deb12u10`)
and `gcc-12` (`12.2.0-14+deb12u1`) directly (not merely upstream links), as required by LGPL-2.1
and GPL-3.0.

## TLS and HTTP Crates (`crates/nac-http`)

| Crate | Purpose | Licence |
|---|---|---|
| `rustls` | TLS 1.2 / 1.3 implementation | Apache-2.0 OR ISC OR MIT |
| `rustls-webpki` | X.509 certificate verification | ISC |
| `ring` | Cryptographic primitives (compiled for ARMv7 with pinned `zig cc`) | ISC-style / OpenSSL / BoringSSL (see crate `LICENSE`) |
| `webpki-roots` | Mozilla root CA certificates compiled into the binary | CDLA-Permissive-2.0 |
| `httparse` | HTTP/1.1 response head and chunk-size parser | MIT OR Apache-2.0 |

## Sound Crates (`crates/nac-video`)

| Crate | Purpose | Licence |
|---|---|---|
| `symphonia-codec-aac`, `symphonia-core` | AAC decoding in Drive-in, used unmodified | MPL-2.0 (`LICENSES/MPL-2.0.txt`) |

## Project Website (`site/`)

| Asset | Origin | Licence |
|---|---|---|
| `mark-github` SVG icon (inlined in `site/index.html`) | GitHub Octicons (`primer/octicons`) | MIT |
| `site/fonts/Questrial-Regular.ttf` | Questrial Regular | SIL Open Font License 1.1 (`site/fonts/Questrial-OFL.txt`) |
