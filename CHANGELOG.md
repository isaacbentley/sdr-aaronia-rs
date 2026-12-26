# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [v0.17.2] - 2026-12-26

### Added

- `SpectranSource::last_read_first_sample_ns` and `NativeSdkSource::last_read_first_sample_ns`: the device's time of the first sample that the most recent read returned, kept through samples held over between reads, gaps and rate changes; `None` when that read returned no samples, and after a stop, an HTTP reconnect, or a native retune or span change until the next read that does. It is the device's clock as the stream states it, not UTC. `last_timestamp_ns` keeps its meaning, the last packet received; on HTTP it now has the resolution of `PacketMetadata::start_time_ns`.

- `PacketMetadata::start_time_ns`: a packet's start at the finest resolution its header states. A live SpectranV6 prints `startTime` to the microsecond and also states the time of day (`startTimeDay`) with nanosecond digits; where the two are the same instant, the finer one dates the packet, and so `last_read_first_sample_ns` and `last_timestamp_ns` on the HTTP backend. A `startTimeDay` that is not the start's time of day, or is a whole number (the vendor's example shows an integer), is not used.

Tests used synthetic packets and the mock SDK. The native SDK path is Hardware-unverified.

## [v0.17.1] - 2026-12-22

### Performance

- Speed up native Rx12 delivery by separating the samples requested by the caller from the remainder saved for the next read. Keep padded packet handling and replace non-finite IQ components individually.
- Convert binary Int16, Float16 and Float32 spectrum, histogram and category payloads in batches.
- Process adjacent pairs and rows together in the last step of the inverse wavelet transform for compressed spectra.

The public API and CPU requirements are unchanged. Tests used synthetic data and the mock SDK. Physical SPECTRAN testing is pending.

## [v0.17.0] - 2026-12-21

### Native SDK

- Native spectra represent missing bins as negative infinity. A missing measurement can no longer become a 0 dBm peak.
- Expose sweep frequency bounds, mean time per spectrum, USB SuperSpeed status, packet warning counts and the applied ECO receiver offset.
- Automatically separate the RF and demodulator centers on explicit ECO receive-only transceiver opens when the band fits. Keep TX off.
- Expose `DRIVER_VERSION` for capture metadata.

Consumers of `read_spectra` should exclude non-finite bins from averages and visit counts while retaining their frequency positions. Existing IQ receiver opens keep their original tuning behavior.

The changes were tested with the mock SDK and checked for Windows. Physical SPECTRAN testing is pending.

## [v0.16.1] - 2026-12-21

- This release includes the [v0.16.0 native SDK changes](https://github.com/isaacbentley/sdr-aaronia-rs/blob/v0.16.1/CHANGELOG.md#v0160---2026-12-21), including ultra-fast hardware sweeps, ECO DC correction and fixes for device selection, HF tuning and TX bandwidth. The dependency check stopped the v0.16.0 release before publication.
- Require `serde_json` 1.0.157 or newer for the HTTP client and update the lockfile to use Serde 1.0.230 and `pin-project-lite` 0.2.19.

## [v0.16.0] - 2026-12-21

### Native SDK
- Choose a normal or ultra-fast hardware sweep with `set_sweep_speed`. The default leaves the existing setting alone. Sweep setup checks the required controls and accepts devices without a VBW control.
- Set the ECO receiver's fast DC correction width, bypass the filter, or restore its original state with `DcCorrection`. The unified receiver retains the setting across restarts.
- Open the selected device by serial and reject a busy device. A running unified ECO IQ receiver reopens when tuning from above 8 MHz to 8 MHz or below and reports the stream break.
- An explicit ECO IQ transceiver receive session disables TX and sets the RF and demodulator controls separately. ECO TX uses at least 20 MHz of hardware span, independent of the packet rate. Center, span and gain are checked against device readback.
- Corrected the documentation on native ECO IQ power scaling. The driver preserves the SDK sample scale. See [the SDK notes](https://github.com/isaacbentley/sdr-aaronia-rs/blob/v0.16.0/docs/SDKSPEC.md#eco-native-iq-dc-correction-and-hardware-sweep) for hardware limits and sources.

### Changed
- The crate is an ordinary Rust library: its manifest no longer declares the `cdylib` and `staticlib` crate types. They made every build of the crate, as a dependency of another crate too, also link a shared library and write a static library holding every dependency and the standard library, which no Rust dependent uses. Measured on 0.14.0 with `futuresdr` enabled, on macOS arm64: 300 MB of archive and 23 MB of shared library per debug configuration, 92 MB and 7 MB in a fat-LTO release build, and the crate's own compile step took 7.9 s with them against 3.9 s without (debug). The C library is built on request and is the same library (same 72 exported `spectran_*` functions): `cargo rustc --release --lib --crate-type staticlib` or `--crate-type cdylib`, with the features you need. The SoapySDR plugin's CMake build and `tests/asan/run_asan.sh` do this themselves, so building the plugin is unchanged; a build script of your own that ran `cargo build` to get `libsdr_aaronia_rs.a`, `.so`, `.dylib` or `sdr_aaronia_rs.dll` must run `cargo rustc` instead.
- The `futuresdr` feature no longer enables FutureSDR's `audio` feature, which brought cpal, rodio and symphonia with every codec into the build (39 crates on macOS and Windows, 31 on Linux, about a quarter of the compile time of a `futuresdr` build) for one example: no block in this crate plays or records sound. A crate that relied on `sdr-aaronia-rs` to switch FutureSDR's audio blocks on must enable `futuresdr/audio` itself. `examples/noaa_scanner.rs` now needs the new `futuresdr-audio` feature.
- `reqwest` is built without its default features. System proxy detection is gone (every client was already built with `.no_proxy()`, so it could not run), as are charset decoding (RTSA's bodies are read as bytes or JSON) and the unused `blocking` client: 8 crates fewer on macOS, 9 on Windows. TLS and HTTP/2, the other two defaults, are the new `tls` feature.
- The SoapySDR module is linked with the Rust archive's symbols hidden (`-load_hidden` with ld64, `--exclude-libs,ALL` with GNU ld and lld) and with unreferenced code dropped (`-dead_strip`, `--gc-sections`), and a Release build leaves local symbol names out of it (`-DAARONIA_STRIP_MODULE=OFF` keeps them). The module used to export some 9,700 symbols of the Rust library and its dependencies, which kept nearly all of the archive in it: on macOS arm64 it goes from 14.6 MB to 6.3 MB (8.1 MB with names), on Linux arm64 with `native-sdk` from 21.3 MB to 6.6 MB (13.4 MB with names). It no longer exports the `spectran_*` C API; SoapySDR loads a module through its registration, not its exports. MSVC and MinGW builds are linked as before.

### Added
- The `tls` feature, on by default: `https://` base URLs (an RTSA server behind a TLS-terminating proxy) and HTTP/2 when that proxy offers it, through rustls and aws-lc. With default features nothing changes. A build that reaches RTSA directly over `http://` can leave it out (`default-features = false, features = ["http", "file"]`): the HTTP client then adds 1.5 MB to a linked binary instead of 4.7 MB (macOS arm64, fat LTO), 16 to 20 fewer crates are built and no C code is compiled, and an `https://` URL is refused when the client is built, with an error naming the feature. A crate that already used `default-features = false` and needs `https://` must add `tls`.
- The `futuresdr-audio` feature: `futuresdr` plus FutureSDR's audio blocks, for `examples/noaa_scanner.rs`. Like `futuresdr`, it needs a nightly toolchain.

## [v0.15.0] - 2026-11-21

### Changed
- `HttpSource` and `SpectranSource`'s HTTP backend run on one internal stream engine (`src/http_engine.rs`) instead of two separate clients: opening `/stream`, the 5 s header and stall timeouts, chunk decoding, gap detection, reconnecting with backoff, re-applying tuning on reconnect, the `listen_only` gate, restarts and stream-break events are implemented once. Each front-end keeps its own reconnect policy — `SpectranSource` 250 ms doubling to 4 s with 5 attempts (none with `auto_reconnect(false)`), `HttpSource` every second without limit — and the public API is unchanged. DESIGN.md §4.2 lists what each front-end still owns.
- `HttpSource` no longer blocks `work()` for its one-second reconnect delay: it waits the delay out 20 ms at a time, servicing its inbox, so a flowgraph stops promptly while the server is away. It no longer reads `/info` on each reconnect, only at the first start.
- The `futuresdr` feature no longer pulls in `futures-timer`.
- MSRV 1.100, declared as `rust-version` in `Cargo.toml` and `python-aaronia/Cargo.toml` (neither declared one before); dependency upgrades: `seify` 0.21 → 0.26, `libloading` 0.7 → 0.9, `arrow` 59 → 60 (Python bindings) and `criterion` 0.5 → 0.8 (benches), with the `tokio` (1.54), `bytes` (1.12), `url` (2.5), `bitflags` (2.13), `half` (2.7), `tempfile` (3.27), `widestring` (1.2) and `proptest` (1.12) requirements raised to their current releases. `pyo3` and `numpy` stay at 0.29 because `arrow`'s `pyarrow` feature still requires pyo3 0.29; `futuresdr` moves to 0.10 (next entry). CI's Miri job keeps its pinned `nightly-2026-01-01`, which is older than the MSRV, and passes `--ignore-rust-version`.
- The FutureSDR blocks target FutureSDR 0.10 instead of 0.0.39. `HttpSource`, `HttpSink` and `SdkSinkBlock` implement 0.10's `futuresdr::runtime::dev::Kernel`, whose callbacks take `&BlockMeta` rather than `&mut BlockMeta`, and their generated port getters (`HttpSource::output()`, `HttpSink::input()`, `SdkSinkBlock::input()`) return 0.10's circular buffer types. Their constructors and builders, the `Complex32` ports and their names (`"output"`, `"input"`), `StreamStats` and the `restart_pending` retune, stream-break reporting, `listen_only`, the reconnect policy, the `HttpSink` batch timing and drain on input end, and the `SdkSinkBlock` burst scheduling are unchanged. Flowgraph code changes with FutureSDR's own API: `fg.add(block)?` returns a `BlockRef` where `fg.add_block(block)` did, `fg.stream_dyn(src, "output", dst, "input")?` replaces `connect_dyn`, `connect!` comes from `futuresdr::prelude`, `Runtime::run`/`run_async` return a `TerminatedFlowgraph`, and `futuresdr::blocks::audio::AudioSink::new` returns a `Result`. **FutureSDR 0.10 enables unstable language features, so the `futuresdr` feature — and any `--all-features` build — needs a nightly toolchain**; a stable compiler stops in `futuresdr` with `E0554`. 0.10's scheduler still polls blocks on its own `async-executor` threads with no Tokio context, so `HttpSource` keeps entering the Tokio runtime it was built in around each engine future.
- The seify backend implements seify 0.26's traits, so code using it must depend on seify 0.26. seify 0.26 ranges cannot be empty: `frequency_range`, `get_sample_rate_range` and `gain_range` return `seify::Error::Unsupported` for a range the source does not report (all three during file playback) instead of an empty `Range`.
- `Error::SdkLoader` (`native-sdk` on 64-bit Linux and Windows) wraps `libloading` 0.9's `Error`, whose variants differ from 0.7's.
- CI splits along the toolchain line, so every feature but `futuresdr` stays covered on stable, where downstream crates build `http` + `file` + `native-sdk`. The stable jobs pass `--features http,file,ffi,seify,native-sdk` instead of `--all-features` (Build & Test on Linux, macOS and Windows: clippy, tests, coverage), and cargo-hack runs with `--exclude-features futuresdr`. A new `nightly` job runs clippy and `cargo test` with `--all-features` on the pinned `nightly-2026-11-21`, on Linux and Windows because `SdkSinkBlock` (`futuresdr` + `native-sdk`) builds only there, and checks `futuresdr` on its own with cargo-hack. The release gate's `cargo semver-checks` checks the same stable feature list, so the FutureSDR block API is not semver-checked: its baseline, v0.14.0, depends on futuresdr 0.0.39, whose futuredsp 0.0.8 no longer builds on current nightlies (`fadd_fast`). `scripts/ci-local.sh` mirrors the split, and CONTRIBUTING.md describes how to run both halves.
- Boolean device arguments are parsed by one function (`kwargs::parse_bool`, C `spectran_parse_bool_arg`) in the SoapySDR plugin and the seify backend: `true`/`1`/`yes`/`on` and `false`/`0`/`no`/`off` in any letter case, anything else an error naming the argument. The plugin used to read `listen_only` and `reconnect` as true unless the value was `0`/`false`/`no` and `sdk` and `tx` as true only for `true`/`1`; seify read `sdk` and `listen_only` as true only for `true`/`1`, so `listen_only=yes` was listen-only through SoapySDR and not through seify. `SoapySDR::Device::make` now throws on a malformed boolean and enumeration lists no device for one.
- `SpectranSeifyDevice::from_args` sets only the tuning it is given. Without `freq=`, `rate=` or `ref_level=` it used to write 100 MHz, 1 MS/s (a rate the device does not have) and -20 dBm; it now leaves the library defaults (2.44 GHz, 15.36 MS/s, -20 dBm).
- `SdkSinkBlock` marks its first burst `STREAM_START`, stops consuming input while its schedule is more than 250 ms ahead of the device's master stream clock (an upstream faster than real time used to be sent to the device in one go, each burst timed further into the future), and in `deinit` waits up to 1 s for the scheduled bursts, sends a zero-sample `STREAM_END` packet and stops the transmitter, which used to stay started until the block was dropped. Hardware-unverified, like the rest of the TX path.

### Fixed
- `SpectranSource` over HTTP decodes with the recovering parser, as `HttpSource` did: an undecodable packet no longer discards the packets decoded before it in the same chunk, it is flagged as a break (`take_overrun`) where it sat, and a run of them no longer forces a reconnect. Such a loss is no longer counted in `cumulative_drops`, which counts server gaps.
- `SpectranSource` re-applies its tuning before every reconnect attempt. It used to try only once per outage, right after the connection was lost, so a server still down at that moment came back on its mission's frequency.
- `SpectranSource`'s 5 s stall timeout counts bytes, as `HttpSource`'s did, rather than complete packets, so a live connection is not dropped for a packet that takes long to arrive.
- `SpectranSource` warns once that the stream carries non-IQ packets, instead of once per packet.
- `SpectranSource` no longer flags an overrun on its first packet when the connection before it delivered nothing.
- `HttpSource` writes the `/control` streaming stop after every connection that ends, including one that lost its framing.
- Native-SDK reads stop at their poll budget when the device queues only packets without samples: after 64 of them in one pass the budget applies to them too. Each was consumed without sleeping, so such a stream could hold `read_samples_deadline` (and the SoapySDR plugin's lock) past its timeout. `NativeSdkSource::find_devices` stops at 64 devices if the SDK never reports the end of the list.
- `NativeSdkClient::get_config_name` gives `AARTSAAPI_ConfigGetName`, which takes no length, a 1024-element buffer and terminates it, instead of exactly the 80 elements the vendor documents.
- packaging/homebrew/README.md no longer says the module directory is pinned to `modules0.8`; the formula reads the ABI from `SoapySDRUtil --info`.

### Added
- C API: `spectran_sink_get_config` and `spectran_parse_bool_arg` (include/spectran.h). Rust: the `kwargs` module, `NativeSdkSource::MAX_ENUMERATED_DEVICES`.

### Security
- Transmit safety. `NativeSdkSource::configure_iq_transmitter` fails when the device lacks `main/centerfreq`, `main/spanfreq` or `main/transgain` instead of warning and leaving that setting as the device held it, resolves all three before writing any, and refuses a gain outside the range the device declares for `main/transgain` (or a device that declares no usable range). The SoapySDR plugin's `getFrequency`/`getSampleRate`/`getGain` for TX report the sink's own configuration (new C function `spectran_sink_get_config`) rather than the receiver's centre and rate, which the sink was never set to: without a `freq=` argument the plugin reported the RX frequency and transmitted on the sink's 1 GHz default. `setFrequency`, `setSampleRate` and `setGain` for TX throw on a non-finite value, a gain outside the advertised -50 to +10 dB, a missing transmit path or a refused write instead of logging and keeping the old setting; `tx_gain=` is range-checked the same way. `writeStream` with `SOAPY_SDR_HAS_TIME` returns `SOAPY_SDR_NOT_SUPPORTED` and sends nothing; it used to log a warning and transmit about 20 ms later.
- `AARONIA_SDK_PATH` must be absolute: a relative value is ignored with a warning and detection falls back to the default install path, instead of loading the vendor library (and running `RTSAFileTool`) from a directory resolved against the working directory. The variable is documented as trusted in `detection` and docs/USAGE.md, with the reason the SDK install root stays on the Windows DLL search list after the load.
- Release pipeline. Every third-party action in every workflow is pinned to a commit SHA. The release builds wheels and the SoapySDR plugin with `--locked` (the plugin's CMake build passes it by default; `-DAARONIA_CARGO_LOCKED=OFF` opts out) and without `rust-cache`, publishes `SHA256SUMS` with the release assets, and attests their build provenance (`gh attestation verify`). The crates.io job runs in a `crates-io` GitHub environment.
- HTTP client hardening against an untrusted RTSA server. No request follows a redirect (`rtsa_client_builder` sets `Policy::none()`; a 3xx is an `Error::Http`): a 307/308 used to replay a `/control` or `/remoteconfig` `PUT` at whatever host the server named, and a redirected `/stream` took its samples from there. A `/stream` packet may declare at most 16 MiB of payload (was 256 MiB, which one header could turn into over a gigabyte of buffered and decoded samples); a larger one is dropped as lost. `SpectranSource` bounds what its reader task queues at 8 Mi samples as well as 100 packets. An int16 `scale` whose reciprocal is not a normal `f32` (`1e-40`, `1e40`) is ignored in favour of the stream's `?scale=` or the default, instead of decoding the packet to `inf`/`NaN` or zeros. Server-supplied names (title, mission, inputs, blocks) are logged escaped.
- Credentials. Userinfo in a base URL (`http://user:password@host`) is replaced with `[REDACTED]` in every log line and error that quotes the URL. `UserInfo`'s `Debug` no longer prints the token. Building a client that sends credentials over plain `http://` to a non-loopback host warns, once per host.
- `SpectranSource` reconnects restore only a tuning the device accepted. A retune whose `PUT` failed used to stay published and be applied by the next reconnect while `config` kept the old value; a setter and the reconnect's re-tune are now serialised, so a stale re-tune cannot land after a newer one; and a source started `listen_only` re-applies nothing after `listen_only` is switched off until one of its setters has succeeded (it used to push its never-applied configuration).
- The HTTP stream engine survives a caller abandoning it mid-`/control` write (it used to be left finished for good, which `HttpSource` read as an idle stream), and gives its best-effort streaming start/stop writes 3 s instead of the control plane's 30 s, so a `/control` that never answers no longer holds `HttpSource::work()` for a minute per reconnect.
- `.rtsa` files. `RtsaSource::open` passes `RTSAFileTool` the capture as an absolute path (a name beginning with `-` was read as an option), stops it after a minute plus a second per MiB of input, and stops it if it writes more than 64 times the input (at least 256 MiB). Sample reads check the bytes are in the file before allocating for them, so a chunk header declaring gigabytes in a small file fails with the same `UnexpectedEof` without the allocation.

## [v0.14.0] - 2026-11-20

### Changed
- The default RTSA HTTP Server URL is now `http://localhost:42664`, RTSA-Suite's current default, instead of port `54664`: the `SpectranSource` localhost fallback, `HttpSinkBuilder::default`, Python `open()` and `diagnose()`, and the SoapySDR plugin's default `url` all use it. Missions saved with an earlier RTSA-Suite keep `54664` and need that URL passed explicitly; a failed connection to either port names the other in its error and in `aaronia-doctor`'s fix.
- `listen_only` is HTTP-only. With the native SDK backend forced, `SpectranSource::new_with_options` (and so `spectran_source_build` and Python `start_streaming`) fails with `Error::Config` instead of opening the device and writing its centre, span and reference level; auto-detection with `listen_only` picks localhost HTTP over an installed SDK.

### Added
- `DEFAULT_HTTP_PORT`, `DEFAULT_HTTP_URL`, `LEGACY_HTTP_PORT` and `http_port_mismatch_hint` at the crate root.

### Fixed
- Native-SDK deadline reads (`SpectranSource::read_samples`, `read_samples_deadline`, `read_samples_dual_deadline`, and the C ABI, SoapySDR and seify reads over them) no longer return samples from two packet geometries. A retune that landed while a read was still polling, or right after a carried packet tail, was appended to the same buffer and `capture_frequency_hz()` labelled all of it with the new centre; the read now stops at the boundary and the new-geometry samples start the next one.
- `SpectranSource::set_listen_only(true)` on a running HTTP source reaches the reader task, so a later reconnect no longer re-applies tuning with a `/control` PUT.
- The unified HTTP reader abandons a `/stream` connection that delivers nothing for 5 s (a hung server, a half-open TCP connection) and takes its reconnect path, and `HttpEndpointsClient::start_stream` fails with `Error::Io` of kind `TimedOut` when no response headers arrive within 5 s. `HttpSource` bounds its `/stream` open the same way, so neither `init` nor a reconnect can wait forever for headers.
- `HttpSink` starts each TX batch at the previous batch's exclusive end time, closing a one-sample hole between batches.
- A `/stream` packet header that is well-formed JSON but not the packet schema is logged with its serde error (on the first occurrence, then every 1000th) rather than only counted as a parse error while the stream yields nothing.
- `parse_frequency` no longer panics on input whose last character is multi-byte, such as `"433㎒"`.
- `native-sdk` builds on 32-bit Linux and Windows: `Error::SdkLoader` and `Error::SdkApi` share the native module's 64-bit gate.
- `HttpEndpointsClient::find_iq_demodulator_block_name` and the `/remoteconfig` read-back used by block discovery map a non-success status such as 401 or 403 to `Error::Http`, like every other request, instead of `Error::Transport`.
- `HttpSource` recovers a poisoned shared-stats lock instead of silently skipping stats refreshes, link-budget verdicts, device-health readings and consumer restart requests.
- A huge `HttpSourceBuilder::buffer_size` no longer overflows or aborts the build: the up-front buffer reservation saturates and is capped.
- An RTSA `SAMP` chunk whose stride and sample index overflow a file offset is an `Error::FileFormat` on read and seek, not a wrapped seek or an arithmetic panic.
- `SpectranSource::capture_frequency_hz()` reports `0.0` after an HTTP read whose packets carried no valid centre, instead of the previous read's frequency.
- SoapySDR `writeStream` passes the burst's end time (`start + duration`) to `spectran_sink_write_samples`, which takes an end time, not a duration; `setBandwidth` ignores a non-finite bandwidth.
- Documentation brought in line with the code: `Decompressor::decompress` does not itself reject `DSPT_IQ`-shaped input (the file reader refuses compressed IQ chunks), the file reader decodes single-block compressed spectra (`docs/FILESPEC.md`), the dual-channel interleave is `Rx12`, `AARTSAAPI_DeviceInfo` flags are C++ `bool` bytes, the Windows SDK load uses `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | USER_DIRS | SYSTEM32` and deliberately not `DEFAULT_DIRS` (`docs/SDKSPEC.md`), `open_detected_device` maps `raw` to the ECO's `iqreceiver`, seify RX gain is the reference level in dBm, Python `last_timestamp_ns` covers the native SDK too, the `spectran.h` TX-flag example uses the `SEGMENT_*` flags, and `DEFAULT_LINK_FORMAT` notes that `SpectranSource` streams `float32` by default.

## [v0.13.3] - 2026-11-10

### Added
- `SpectranSource::new_with_options`, `SpectranSourceBuilder::listen_only`, `spectran_source_builder_listen_only`, SoapySDR `listen_only` device arg, and Python `SpectranSource.listen_only` to connect to HTTP streams without issuing `/remoteconfig` or `/control` tuning writes.
- `SdkSink` and `SpectranSink` serial selection (`device_serial` / `spectran_sink_builder_device_serial`) plus C ABI TX controls (`spectran_sink_set_center_frequency_hz`, `spectran_sink_set_sample_rate_hz`, `spectran_sink_set_trans_gain_db`, `spectran_sink_get_master_stream_time_ns`) and full SoapySDR TX frequency, sample-rate, gain, serial, and burst-timestamp support.
- `AARONIA_NATIVE_SDK=ON` enabled by default on 64-bit Linux and Windows SoapySDR builds (including CI and release artifacts), and crate-root re-exports completed across `sdr-aaronia-rs`.

### Fixed
- Wrapped all 48 `extern "C" spectran_*` entry points in `catch_unwind`, made `FFI_RUNTIME` initialization fallible and `LocalSet`-safe, saturated `Instant` read deadlines, and tightened `SpectranSource *` pointer typing and alignment checks in `include/spectran.h` and `src/c_api.rs`.
- Serialized concurrent `&self` C++ config-tree queries on `NativeSdk` via `device_query_lock`, bounded `num * stride` and validated `fp32` alignment and negative `packet.size` in `read_samples_within`, guarded null config nodes and NUL-terminated device serials, preserved SDK refcounts and intentionally leaked `libloading::Library` on failed teardown, rolled back partial device/packet state on errors, supported `iqtransceiver` RX mode, and reset carry buffers on `set_rf_span_hz`.
- Replaced `PySpectranSource` `RefCell` state with a `Mutex` acquired exclusively inside `py.detach(...)` and detached the GIL with a bounded `shutdown_timeout` in `Drop`, eliminating re-entrant borrow panics, `pyo3-log` ABBA GIL deadlocks, and runtime teardown hangs; declared `numpy` and optional `pyarrow` dependencies in `python-aaronia/pyproject.toml`.
- Eliminated the `StreamParser::skip_bytes` black-hole DoS when binary packet headers exceed `MAX_BINARY_PAYLOAD` by resynchronizing via `find_next_header`, sanitized `NaN`/`±Inf` binary floats to `0.0`, trimmed trailing URL slashes, validated `http`/`https` schemes, skipped redundant `/remoteconfig` writes + 500 ms sleeps on HTTP reconnect, dynamically discovered `Block_*` nodes while tolerating unlicensed `/remoteconfig`, and supported wideband V6 HTTP sample rates.
- Flushed queued HTTP TX batches before `FutureSDR` sink teardown instead of aborting in-flight frames, and fixed `SdkSinkBlock` zero-burst livelocks, monotonic burst timestamp scheduling, and `io.call_again` signaling.
- Added single-wavelet-block decompression support for compressed `.rtsa` `Spectra` chunks, pinned default multi-substream file cursor reads/seeks to the primary sub-stream, skipped non-IQ `Spectra` chunks in `SpectranSource` file reads, and stepped up out of `<install>/sdk` when locating RTSA XML configs and `RTSAFileTool`.
- Mounted `.dmg` disk images via `hdiutil` in `packaging/homebrew/soapy-aaronia.rb` with architecture guards and dynamic SoapySDR module ABI detection.
- Updated `rustls` (`0.23.46`), `rustls-webpki` (`0.103.16`), `tokio` (`1.54.1`), `webpki-root-certs` (`1.0.12`), and `async-executor` (`1.14.1`) in `Cargo.lock` to resolve RustSec advisories and yanked crate entries.

## [v0.13.2] - 2026-10-15

### Fixed
- `HttpEndpointsClient` now configures `.no_proxy()` on `reqwest::Client`, preventing corporate/system `HTTP_PROXY` environment variables from hijacking localhost or LAN RTSA-Suite connections.
- `HttpSource` (`FutureSDR` block) wraps its async `init`/`work` bodies in a poll-scoped Tokio context guard (`WithTokioHandle`) instead of calling `Handle::block_on`, preventing nested runtime panics when driven inside a Tokio worker thread.
- `HttpSource::apply_initial_tune` now falls back to `/control` (`configure_capture`) when `/remoteconfig` returns HTTP 200 without applying `center_frequency_hz` or `decimation_index` (unlicensed `/remoteconfig`; see https://aaronia.com/en/software-licence-remote-config) as well as on transport errors.
- Guarded HTTP streaming metadata and sample payloads (`float16`, `float32`, spectrum, and JSON paths) against non-finite (`NaN`/`±Inf`) values so corrupt headers or sample words cannot poison downstream DSP state or observed stream geometry.
- `NativeSdkSource` now clears carry-over sample buffers on `configure_iq_receiver_with_options`, uses precision-preserving `epoch_seconds_to_nanos` for `last_timestamp_ns`, populates `device_mode` in `device_capabilities`, and prevents empty or invalid-stride packets from prematurely latching `got_packet` during deadline reads.
- `SpectranSource::read_samples` now honours `config.read_timeout` on the `NativeSdk` backend via `read_samples_deadline`, validates finite tuning inputs across all backends, and clears stale `rf_span_hz`/`decimation_factor` overrides when `set_sample_rate_hz` is called.
- Hardened RTSA chunk parsers (`STRM`, `SAMP`, `SSTR`, `ANTA`, `MDTT`) with minimum header size checks to reject truncated chunk headers before seeking.
- `SpectranSeifyDevice` now uses `tokio::task::block_in_place` when called from a multi-thread Tokio runtime, recovers poisoned mutex locks, and reports observed file/stream frequencies in `frequency()`.
- `python-aaronia` now clears `force_source_type` when `http_base_url` or `file_path` is reset to `None`, and stops any active stream on `start_streaming` re-entry or `Drop`.
- macOS SoapySDR release artifacts are now packaged as `.dmg` disk images instead of `.tar.gz`, and macOS Python wheels build cleanly without the Linux/Windows-only `native-sdk` feature.

## [v0.13.1] - 2026-10-08

### Added
- `NativeSdkSource::configure_sweepsa_with_reference_level` applies an optional
  reference level to native spectrum sweeps, backported from Specola's vendor
  update. Explicit levels require valid SDK bounds and are checked before any
  configuration write; unsupported/missing settings fail instead of being ignored.
  The existing `SweepsaConfig` layout and `configure_sweepsa` API remain compatible.


## [v0.13.0] - 2026-10-08

### Added
- Native IQ packet RF span and centre metadata, independent of the actual IQ
  sample clock. Mono and dual reads preserve that geometry with carried samples.
- Direct SDK capability queries: configuration bounds, clock/channel/decimation
  options with their original enum indices and disabled flags, selected mode,
  and SDK version. Missing metadata stays unknown; no RTSA app is required.
- Receive-only `NativeReceiverOptions`: explicit family/mode, IQ receiver RF
  span, or enabled raw clock/decimation selection. SDK configuration bounds are
  checked before writes. They are not a hardware qualification certificate.
- Versioned capability JSON and RF-span controls in C and Python; device-derived
  ranges and observed RF bandwidth in seify and SoapySDR. Windows/Linux Python
  release wheels now enable `native-sdk` (the proprietary SDK remains separate).
- An opt-in, serial-selected `native_sdk_qualification` example for receive-only
  span changes and repeated device stop/reopen checks.

### Fixed
- Failed SDK opens close any partially allocated device. Connect/start failures
  attempt stop, disconnect and close while preserving the original error.
- Stop attempts all cleanup steps, returns the first failure, clears carried IQ
  and observed metadata, and retains a failed-close handle for a Drop retry.
  Repeated start/stop calls are idempotent; unified restart reopens the same
  selected serial and settings, without silently switching devices or backend.
- SDK global initialization/shutdown reference counting is serialized across the
  initialized-state transition.
- IQ receiver span validation uses the opened mode's `main/spanfreq` bounds,
  rather than the legacy V6 raw-clock constraint. Runtime native setters use the
  same configuration path as construction.
- Reads stop before a queued packet changes centre, IQ rate or RF span, and a
  carry-only read does not wait for another SDK packet.
- Native capabilities and sensors no longer come from an unrelated HTTP server.
- Unknown SDK modes cannot reinterpret spectra as IQ or IQ as spectra.
- SoapySDR tolerates an unknown discrete sample-rate ladder and reports native
  bandwidth from packet metadata. An RX open no longer attempts TX setup.
- Release publication is gated on full CI, with semver checked against the
  previous reachable release instead of a fixed historical tag.

### Migration and qualification
- This 0.x minor release adds public config fields and SDK mode enum variants.
  Build `SpectranConfig` with `..Default::default()` and review exhaustive mode
  matches. Existing C struct layouts and functions are retained.
- Explicit `spectranv6eco/raw` is preserved; automatic ECO selection remains
  `iqreceiver`. Explicit raw clock/decimation controls replace the legacy rate
  request; the actual delivered rate comes from IQ packets.
- Soapy TX setup requires explicit `tx=true`, a native backend and compatible
  licensed hardware. TX and dual-RX remain hardware-unverified here.
- Windows ECO mono qualification passed five stop/reopen cycles at RF spans
  44, 20, 10, 5 and 44 MHz. The 44 MHz span carried about 59.214 MS/s; the lower
  spans carried 30, 15 and 7.5 MS/s. One initial discontinuity was reported, with
  no additional discontinuities during this short trial. Signals was restored.
  This is not an endurance, amplitude-calibration or all-model certification.
  See [native SDK compatibility](docs/NATIVE_SDK_COMPATIBILITY.md).

## [v0.12.0] - 2026-09-29

### Removed
- **The `sdr-source` feature, and with it the dependency on `orecchiette-sdr-source-rs`.**
  `SpectranSdrSource` and `SpectranBackend` (the `SdrSource`-trait facade over the async
  source), the `sdr_source` re-export module and the `channel_hopping` example were one
  consumer's adapter, and they live beside that consumer now (Specola's `sdr-aaronia-source`
  crate), so this crate stands on its own: `default` is `http`, `file` and `ffi`, and
  `crossbeam-channel` goes with the adapter. A caller that used the facade builds the same
  thing from `SpectranSourceBuilder` and its own trait; the code is 670 lines and GPL, take it.

### Added
- **`HttpSource` reports where the stream broke**, not just how often.
  `HttpSourceBuilder::with_stream_breaks` takes a `StreamBreakSink` (see the
  new `stream_break` module) and the source calls it with the **absolute index
  of the first sample after each discontinuity**, in its own output stream:
  a server gap the drop detector saw, a capacity trim, a reconnect, and a
  centre or rate change the device declared. Optional; a caller that does not
  ask pays nothing.

  The counters that were there before cannot be acted on. A consumer carrying
  state across deliveries — symbol timing, carrier tracking, burst framing, a
  recording's contiguity — needs to know *which* samples belong to the old
  epoch, and "the server skipped 3 times" does not say. Breaks are held against
  the samples still queued and emitted only as those samples are produced, so a
  later trim cannot move an index already reported; samples the source discards
  never occupy an index at all.

- `StreamParser::process_data_recovering` and `ParsedItem`: a malformed
  packet becomes a `ParsedItem::Lost` in stream order instead of an `Err` that
  discards the rest of the chunk. `process_data` keeps its contract.
- `StreamStats::non_iq_packets_skipped` and
  `StreamStats::packets_lost_to_parse_errors`.

### Fixed
- **A catch-up after a stall no longer trims what it just fetched.** One
  `fetch_samples` sweep drained every chunk the reader task had queued — up to
  64, about a million int16 samples — into a buffer that trimmed a few packets
  deep, so any stall of the consumer longer than a few milliseconds discarded
  most of what arrived during it. Measured live from bigear against a
  Spectran V6 at 15.36 MS/s, where the trim sat at 147 456 samples (~9.6 ms):
  with one flowgraph executor every 45 s run lost samples, 2 to 10 times; with
  two, two runs in five. The trim now sits one sweep above the refill target
  (`catch_up_headroom`: `CHUNK_CHANNEL_DEPTH` chunks of the largest size seen,
  in samples, plus a carried packet), and a sweep takes at most
  `CHUNK_CHANNEL_DEPTH` chunks, so a catch-up always fits. A consumer that falls
  behind now backs up the chunk channel and the socket instead of being
  trimmed, and any loss moves upstream, where the packet timestamps report it
  as a server gap. Re-measured live, same span: one executor 1 gap in 5 runs,
  two executors 0 in 3. The overflow warning no longer names "the first
  moments of a stream" as the expected cause.

  What changes with it, so nothing reads as a regression later:
  `StreamStats::buffer_capacity` still reports the enforced capacity, which now
  includes the headroom and jumps once the first chunk sizes it (about eight
  times the old figure at 15.36 MS/s int16), so a fill ratio reads lower. A
  consumer that stalls now reads its backlog rather than a gap: up to the buffer
  plus the channel, about 150 ms at 15.36 MS/s, which a pipeline faster than
  real time then catches up — including a retune that arrived behind it. The
  buffer can grow to about 10 MB (int16) or 20 MB (float32) during a stall, on
  top of the channel's 4 MB. And because a slow consumer now throttles the
  reads the link-budget meter counts, a window in which a sweep found the chunk
  channel full is marked (`ThroughputMeter::note_consumer_limited`) and yields
  no verdict, rather than one blaming the path for the consumer.
- **A lost packet at a high sample rate is now reported.** `DropDetector`
  flagged a gap only past a fixed 1 ms, and at 61.44 MS/s a 16 384-sample
  packet lasts 267 µs, so a whole lost packet was spliced over silently. The
  tolerance is now relative to the stream: half the packet's own duration, or
  four times the residual observed between contiguous packets (at most three
  quarters of a packet), floored at the timestamps' microsecond resolution
  and still capped at 1 ms, so low rates behave as before.
  `DropDetector::observed_jitter_seconds` exposes the calibration. Not yet
  verified live against a real RTSA stream at a high rate.
- **A compressed spectra or histogram packet no longer swallows the IQ behind
  it.** It was framed at its *uncompressed* size, but a compressed payload is
  a bitstream whose length the header does not carry. It is now reported as
  `ParsedItem::Skipped` where it sat and the parser resynchronises on the next
  header.
- **A skipped non-IQ packet is no longer reported as a gap in the IQ.** Any
  packet whose header was read but whose non-IQ payload could not be decoded
  was a `ParsedItem::Lost`, which `HttpSource` recorded as a `Gap` and counted
  in `packets_lost_to_parse_errors` — a hole claimed in an IQ stream that had
  none. The new `ParsedItem::Skipped { payload, reason }` carries the declared
  payload type; `HttpSource` counts it in `non_iq_packets_skipped` and records
  no break. An undecodable IQ packet, or one whose extent could not be trusted,
  is still `Lost`. (Breaking for exhaustive matches on `ParsedItem`.)
- **A timestamp that steps backwards is a break, not continuity.**
  `DropDetector::observe` returned `Continuous` for a packet starting before
  the previous one ended, however far, and fed the step into the jitter
  estimate, holding the tolerance at its ceiling afterwards. A backward step
  past the tolerance is now `DropResult::Backward { overlap_seconds }`, counted
  in `DropDetector::backward_steps` and kept out of the jitter estimate and
  the drop totals; `HttpSource` records a `Gap` there and `UnifiedSource`
  flags the buffer. (Breaking for exhaustive matches on `DropResult`.)
- **`DropDetector::resync` keeps the jitter calibration.** It was cleared on
  every lost packet and reconnect, and since the estimate grows only from
  residuals already judged contiguous, a server whose residuals sit above
  half a packet raised false drops until it was relearned. `reset` still
  clears it.
- **Compressed spectra decode on a frames × bins grid.** The wavelet grid was
  sized from the square root of one frame's bins, ignoring the frame count
  and dropping bins. Shapes whose layout is undocumented — more than one
  16-spectrum block, depth planes, histograms — are refused instead of
  decoded into a wrong shape.
- **`HttpSource` no longer outputs spectra, histogram or category scalars as
  IQ.** They were queued with the IQ, fed the drop detector (whose timeline
  they are not on) and overwrote `current_frequency` (a marker declares 0 Hz).
  They are now counted and skipped.
- **One undecodable packet no longer costs the connection.** `HttpSource`
  skips it, keeps the packets either side, and records a gap where it sat;
  only an unrecoverable framing error still reconnects.
- **The README's stream-break example is doctested only where it compiles.**
  It uses `HttpSourceBuilder`, which needs the `futuresdr` feature, so
  `cargo test` with default features failed on it; the body is now gated on
  that feature.
- **A stalled `/stream` reconnects.** The reader waited forever on a socket
  that stayed open and sent nothing; it now gives up after 5 s and the source
  takes its ordinary reconnect path.
- **A retune swallowed by a restart is announced after it.** The restart
  discarded the queued `Retune` but kept the baseline it had advanced, so the
  new band was never reported. The baseline now rewinds to the last geometry
  reported.
- **A trim before the first sample publishes one `Initial`**, carrying the
  geometry the first sample arrived under, instead of `Initial` for a
  discarded band followed by `Retune` at the same index.
- **The first-start tune runs even when the connect/run write fails**, takes
  its target from the builder rather than from packet-tracked fields, and is
  marked done once attempted. The connect/run failure is logged at warn.
- **`UnifiedSource` HTTP reads no longer split on a derived-rate wobble.** The
  read boundary compared rates with `!=`; it uses the crate's 10% band.
- **RTSA files:** resync over a corrupt region scans in 64 KiB blocks instead
  of one `seek` per byte (16 MiB of zeroes: 34 s → well under a second); an IQ
  `SAMP` chunk declaring other than one I/Q pair per sample is refused rather
  than read with a mismatched stride; `seek_to_sample` indexes chunks per
  sub-stream, as reads do; and `validate_structure` no longer overflows on an
  absurd sample count.
- **C ABI:** `spectran_source_builder_force_source_type` takes the source type
  as `int` and ignores an unknown value. Taking the `#[repr(C)]` enum by value
  made an out-of-range value from C undefined behaviour. Source-compatible for
  C and C++ callers passing an enumerator.
- **Native SDK:** a packet consumed without being delivered (bad stride,
  oversized, undemuxable) now counts in `cumulative_drops` and sets
  `take_overrun`, like a packet the device itself flagged as dropped.

### Changed
- **Gap detection and sample queuing share one pass over each batch.** They
  were two loops, so every packet's gap was measured against the buffer length
  *before* any of the batch had been appended — the right answer only for the
  first packet in it. No change to what is reported, only to where.
- **Float16 IQ payloads convert in bulk.** The per-sample `f16::to_f32` loop is
  replaced by `half`'s slice conversion, which selects SIMD at runtime on
  AArch64 FP16 and x86 F16C and keeps a portable fallback. Aligned
  little-endian payloads are borrowed in place; an odd-aligned payload — a JSON
  header can leave one at any address — passes through a 1 KiB stack buffer
  rather than a second packet-sized allocation. Big-endian targets keep the
  scalar path. Measured on macOS ARM64 in release, against the scalar
  implementation over three alternating A/B rounds: 36% less time for an
  aligned payload, 10% for an odd-aligned one, at 49 152 and 65 535 IQ pairs.
  Every half-float bit pattern — subnormals, signed zeros and NaN payloads
  included — is compared against the previous implementation at both
  alignments and with odd IQ counts.

## [v0.11.2] - 2026-09-11

### Added
- **`capture_sample_rate_hz()`** on `SpectranSource`, the rate counterpart of
  `capture_frequency_hz()`. It describes the samples a read just returned, not
  the newest rate the background reader has seen, so a consumer that resamples
  or sizes an FFT from it agrees with the block in its hands.

### Fixed
- **A read no longer spans a sample-rate change.** The retune boundary rule
  from 0.11.0 covered frequency only, so a rate change could land mid-block —
  with the returned samples labelled at whichever rate the reader had reached
  by then. Reads now stop at a rate change too, holding the rest for the next
  call, and queued samples keep the rate they were captured at.
- **The HTTP read timeout is a budget for the whole block, not per receive.**
  A read asking for a large block against a slow stream could wait the full
  timeout repeatedly and take far longer than the caller allowed.
- **File tuning setters no longer rewrite the recording's metadata.**
  `set_center_frequency_hz`, `set_sample_rate_hz` and `set_reference_level_dbm`
  overwrote the config on a file source, so the playback then described itself
  by what was asked for rather than by what was recorded.

### Fixed (futuresdr source)
- **The buffer pool is bounded by bytes, not by a fixed count.** It held 256
  buffers of `block_size` regardless of size — 256 MiB at a 1 Mi-sample block.
  Depth is now derived from `block_size` against a 64 MiB ceiling, and a
  `block_size` past that ceiling is rejected at `start()` instead of consuming
  the memory.
- **A refused channel override is no longer retried forever.** A retune the
  device rejected slept 100 ms and tried the same frequency again, indefinitely.
  The rejected frequency is now remembered and skipped until the override
  changes. A retune failure on the *commanded* frequency, which has no such
  fallback, propagates rather than spinning.
- **A parked viewer keeps receiving after its dwell expires.** Reads for an
  override channel were budgeted from the hop deadline, which is already in the
  past once parked — so the read budget was zero and the viewer starved.
- **Packets carry the metadata of the samples in them.** They reported the
  commanded frequency and the source's current rate; they now carry the
  captured pair, and samples whose frequency cannot be confirmed are dropped
  rather than mislabelled.
- **Returning a buffer to a full pool cannot block the pump.**

## [v0.11.1] - 2026-09-10

### Fixed
- **A stream gap now ends the block it precedes, instead of hiding inside
  one.** Read assembly noted a dropped chunk and carried on concatenating,
  so a returned block held samples from both sides of the hole while
  `take_overrun` said only "somewhere in there". A consumer resetting its
  filters once, before the block, still ran the discontinuity through
  them — and for an FM discriminator that is a phase step, i.e. a
  frequency spike that reads downstream as a sync edge.

  A gap has a position, and the only position a consumer can act on is a
  read boundary. The post-gap chunk is now stashed and the block ends,
  exactly as it already did for a retune, with the flag carried to the
  read that begins there. A gap on a read's first chunk still reports
  against that read, since nothing precedes it to split from.

  This also reaches reconnects, which are discontinuities for the same
  reason: the stream stopped and resumed, so the samples either side are
  not adjacent. Reads continue across a reconnect as before, they just
  no longer splice across it.


## [v0.11.0] - 2026-09-09

### Changed
- **A read never spans a retune, and packets carry the frequency they
  were captured at.** The centre frequency now travels through the
  sample channel with the samples it belongs to, so
  `read_samples`/`read_samples_deadline` stop at a frequency boundary
  and `SpectranSource::capture_frequency_hz` reports what the stream
  said, not what was requested.

  Reading the frequency from shared state at consume time cannot work:
  the reader task runs ahead of the consumer, so a buffer parsed before
  a retune would be tagged with the frequency after it. Measured on a
  V6 ECO over RTSA HTTP at 61.44 MSPS, a retune is carried by the signal
  within 24 ms median and 39 ms worst case, and during that window the
  device is still delivering the old centre.

  Callers already handle short reads — `read_samples_numpy` slices what
  it got, and a SoapySDR `readStream` returning fewer than `numElems` is
  ordinary — so the visible change is that a buffer taken across a
  retune is no longer a mixture of two frequencies. `RETUNE_SETTLE` in
  the `SdrSource` facade drops from 75 ms to 20 ms with it: the
  frequency check rejects stale samples exactly, so the drain is only an
  efficiency measure. A 48-tune sweep of every FPV band falls from 28.2 s
  to 5.9 s.

### Added
- **The GPS mode can be set, not just the clock source.** `device/gpsmode`
  decides whether GPS supplies location, time, both, or nothing, and the device
  ships on `Disabled` — in which state no fix is ever reported and
  `gps_time_ns` returns `None` forever, reading as broken rather than
  unconfigured. `SpectranSource::set_gps_mode` writes it on both backends,
  with the same confirm-by-read-back rule as the clock source.
- **`clock_source()`, `clock_sources()`, `gps_mode()`, `gps_modes()`** on
  `SpectranSource`, so reading the current reference no longer means fetching
  the whole capability tree. These read over HTTP; the writes work on both
  backends.
- **Dual-channel RX reaches SoapySDR.** A full V6's two inputs were readable
  from Rust, C and Python but not through the plugin, which reported one
  channel and refused any other. Open with `rx_channel=Rx1And2` and
  `getNumChannels(RX)` reports 2; `setupStream(RX, …, {0, 1})` puts
  `readStream` on the paired read, filling both buffers with the same count.
  The count follows the request, not the model — dual capture is configured
  before the device opens, so a V6 opened single-channel has one channel to
  offer. Still hardware-unverified: the development device is a single-channel
  ECO.
- **`read_samples_dual_deadline`** (Rust) and
  **`spectran_source_read_samples_dual_timeout`** (C), the dual counterparts of
  the existing deadline-bounded reads. `readStream` must honour the
  application's `timeoutUs`, which the blocking dual read ignored.
- **The device's master stream clock is readable from a source.**
  `SpectranSource::master_stream_time_ns`,
  `spectran_source_get_master_stream_time_ns`, Python
  `master_stream_time_ns()`, and SoapySDR `getHardwareTime("master")`. It was
  reachable only through the TX sink before. Unlike `last_timestamp_ns` it
  answers before the first packet, so a caller that must not stamp data to
  1970 has something to read; it is also the clock two receivers are aligned
  on. Native-SDK backend only.
- **Python gained `master_stream_time_ns()` and `gps_time_ns()`**, which the
  Rust and C surfaces already had.
- **[docs/SYNC.md](docs/SYNC.md)** — what the hardware does and does not offer
  for multi-device timing. The vendor API has no set-time, no arm-at-time and
  no trigger in any of its 34 functions, so UHD-style commanded capture is not
  possible; a shared reference plus post-alignment on timestamps is, and that
  is written down with its resolution floor (~240 ns, set by the vendor's own
  `double`). Wired into the doctests, so its snippets cannot rot.

### Breaking changes
- **`get_master_stream_time()` is now `master_stream_time_ns()`**, on
  `NativeSdkSource`, `SdkSink` and `UnifiedSink`, returning `i64` nanoseconds
  instead of `f64` seconds. One unit per dimension, matching every other clock
  the crate reports. `TxBurst` still carries the vendor's `f64` seconds — it is
  written straight into the packet header — so convert with the new
  `utils::epoch_nanos_to_seconds`.
- **`utils::gps_seconds_to_nanos` is now `utils::epoch_seconds_to_nanos`.**
  Two of the vendor's clocks arrive as `float64` epoch seconds, not one, and
  the old name claimed otherwise.

### Fixed
- **A timed-out read no longer discards the staging buffer.**
  `spectran_source_read_samples_timeout` returned early on timeout, past the
  point where it hands the buffer back, so the next read reallocated it — the
  allocation that path exists to avoid.
- **An unrecognised `rx_channel=` is reported, not silently taken as `Rx1`.**
  A typo used to yield a single-channel stream indistinguishable from a working
  dual request.
- **Reading the wrong payload for the open mode is refused instead of answered.**
  Neither the SDK nor the packet says what a stream carries, so asking a
  spectrum pipeline for IQ returned dBm bins reinterpreted as voltages, and
  asking an IQ pipeline for spectra returned complex pairs reinterpreted as
  two-bin frames whose bin spacing was the whole span. Both look like data.
  Measured on a V6 ECO's `rtsa`: 200k "samples" spanning -130 to -59 with a
  mean of -77 and not one value near zero — a dBm distribution, not a voltage
  one. `read_samples`, `read_samples_dual` and `read_spectra` now check the
  open mode and say which payload it carries.

  This also corrects a doc claim: `spectranv6eco/rtsa` was documented as
  yielding IQ at "~0.4 MS/s regardless of the requested rate". It yields no IQ
  at all; that figure was the spectra misread. `spectranv6/raw` genuinely does
  both, IQ on stream 0 and spectra on stream 2, and is unaffected.
- **Capability lists no longer advertise options the device will refuse.** The
  config tree carries a bitmask of enum entries the device is currently
  rejecting, and it was ignored: a V6 ECO with no GPS antenna offered `GPS` and
  `GPS Provider` as clock sources, and `set_clock_source("GPS")` then failed
  against a list that said it would not. Those entries are filtered out, so what
  `clock_sources()` and `gps_modes()` return is what the device accepts.
  Verified live: the six sources advertised are exactly the six it takes.

## [v0.10.0] - 2026-09-08

### Breaking changes

**One name per concept, with its unit.** A field, parameter or getter holding a
bare number now carries its unit (`_hz`, `_dbm`, `_db`, `_s`); a type that
already carries one, such as `Duration`, does not. `span_frequency` is gone: it
meant the IQ *sample rate*, while the same word meant alias-free *bandwidth* in
the link budget. Old names were removed rather than deprecated, since an alias
that kept working would preserve the ambiguity this release exists to remove.
The `spanfreq` device key and the `frequencySpan` JSON field are the vendor's
vocabulary and are unchanged.

| Old | New |
| --- | --- |
| `AaroniaConfig::center_frequency` (field + builder) | `center_frequency_hz` |
| `AaroniaConfig::span_frequency` (field + builder) | `sample_rate_hz` |
| `AaroniaConfig::reference_level` (field + builder) | `reference_level_dbm` |
| `AaroniaSourceBuilder::center_frequency` / `span_frequency` / `reference_level` | `center_frequency_hz` / `sample_rate_hz` / `reference_level_dbm` |
| `AaroniaSource::set_center_frequency` / `set_span_frequency` / `set_reference_level` | `set_center_frequency_hz` / `set_sample_rate_hz` / `set_reference_level_dbm` |
| `SourceInfo::center_frequency` / `span_frequency` / `reference_level` | `center_frequency_hz` / `sample_rate_hz` / `reference_level_dbm` |
| `SourceInfo::sample_rate_hz()` (method) | removed — read the field of the same name |
| `UnifiedSinkConfig::span_frequency`, `trans_gain` | `sample_rate_hz`, `trans_gain_db` |
| `ThroughputMeasurement::max_sustainable_span_hz` | `max_sustainable_bandwidth` |
| `ThroughputMeasurement::stream_sample_rate` | `stream_sample_rate_hz` |
| `LinkBudgetVerdict::sample_rate`, `fit_span_hz` | `sample_rate_hz`, `fit_bandwidth_hz` |
| `RtsaMetadata` / `StreamingSdrConfig` bare quantities | unit-suffixed (`_hz`, `_s`) |
| `HttpSourceBuilder::frequency` / `frequency_str` / `sample_rate` / `reference_level` | `center_frequency_hz` / `center_frequency_str` / `sample_rate_hz` / `reference_level_dbm` |
| `HttpSinkBuilder::frequency`, `sample_rate` | `center_frequency_hz`, `sample_rate_hz` |
| `HttpSource::new` / `with_advanced_options`, `HttpSink::new` parameters | `center_frequency_hz` / `sample_rate_hz` / `reference_level_dbm` |
| `DeviceCapabilities::center_frequency`, `reference_level` | `center_frequency_hz`, `reference_level_dbm` |
| `PacketMetadata::sample_rate()` | `sample_rate_hz()` |

`frequency` became `center_frequency_hz`, not `frequency_hz`: it was always the
centre frequency. The `_str` variants take a string carrying its own units
(`"146.52M"`), so they keep no suffix. `DeviceCapabilities` is
`#[non_exhaustive]`, so callers reach those fields through the API rather than
by literal.

**Rust types name the device: `Aaronia*` becomes `Spectran*`** —
`SpectranConfig`, `SpectranSource`, `SpectranSourceBuilder`,
`SpectranSinkBuilder`, `SpectranSeifyDevice`, `SpectranSeifyRxStreamer`,
`SpectranBackend`, `SpectranSdrSource`.

The vendor name stays wherever it is a frozen contract rather than a
description: the `aaronia_*` C symbols and the `AaroniaSource` /
`AaroniaFfiError` typedefs, the crate, the PyPI package, the Python module,
`AaroniaSoapyDevice`, and `driver=aaronia`. That last is the load-bearing one —
it is typed into GQRX and SDR++ configs already in the world, where breaking it
reads as "device not found" with nothing pointing at the cause.

**Python takes the same vocabulary**, its four exceptions included.

| Old Python | New |
| --- | --- |
| `aaronia.AaroniaConfig` | `aaronia.SpectranConfig` |
| `aaronia.AaroniaSource` | `aaronia.SpectranSource` |
| `aaronia.Aaronia{Connection,Hardware,Timeout}Error`, `AaroniaStreamClosed` | `Spectran…` |
| `cfg.center_freq` | `cfg.center_frequency_hz` |
| `cfg.sample_rate` | `cfg.sample_rate_hz` |
| `cfg.reference_level` | `cfg.reference_level_dbm` |
| `cfg.read_timeout` | `cfg.read_timeout_s` |
| `cfg.native_sdk` | `cfg.force_native_sdk` |
| `src.set_center_frequency()` / `set_sample_rate()` / `set_reference_level()` | `set_center_frequency_hz()` / `set_sample_rate_hz()` / `set_reference_level_dbm()` |
| `open(freq=, rate=, bandwidth=, ref_level=, read_timeout=)` | `open(center_frequency_hz=, sample_rate_hz=, bandwidth_hz=, reference_level_dbm=, read_timeout_s=)` |

`open()`'s keywords changed with them. It is the one-line front door and the
longer names cost the headline example a wrap, but `open(url, bandwidth=10e6)`
gives no way to tell Hz from MHz. `sdk=`, `url=`, `file=`, `serial=`, `format=`
and `scale=` carry no unit and are unchanged.

**The whole C ABI moves to `spectran_*`.** Every exported symbol, the header
(`include/aaronia.h` is now `include/spectran.h`), the opaque typedefs
(`AaroniaSource` / `AaroniaSourceBuilder` / `AaroniaSink` / `AaroniaSinkBuilder`
/ `AaroniaFfiError` / `CAaroniaSourceType` become `Spectran*`), and the plugin
class `AaroniaSoapyDevice` become `SpectranSoapyDevice`. The table below lists
the symbols that also changed shape; the rest changed prefix only, so
`aaronia_x` is `spectran_x`.

What keeps the vendor name: `driver=aaronia`, because it is typed into GQRX and
SDR++ configuration files already in the world and breaking it reads as "device
not found"; the crate, the PyPI package and the Python module, which are
published names; and `AARTSAAPI_*` / `AaroniaRTSAAPI.dll`, which are the
vendor's own.

**The C ABI is renamed with no forwarders**, so a consumer gets an undefined
symbol at link time and this table is the migration guide. `FfiSourceInfo`'s
fields moved with the header in the same commit: C reads them positionally, so
a stale header would go on reading the right bytes under the wrong name.

| Old C symbol | New |
| --- | --- |
| `aaronia_source_builder_center_frequency` | `spectran_source_builder_center_frequency_hz` |
| `aaronia_source_builder_span_frequency` | `spectran_source_builder_sample_rate_hz` |
| `aaronia_source_builder_reference_level` | `spectran_source_builder_reference_level_dbm` |
| `aaronia_source_set_center_frequency` | `spectran_source_set_center_frequency_hz` |
| `aaronia_source_set_span_frequency` | `spectran_source_set_sample_rate_hz` |
| `aaronia_source_set_reference_level` | `spectran_source_set_reference_level_dbm` |
| `aaronia_sink_builder_center_frequency` | `spectran_sink_builder_center_frequency_hz` |
| `aaronia_sink_builder_sample_rate` | `spectran_sink_builder_sample_rate_hz` |
| `aaronia_sink_builder_trans_gain` | `spectran_sink_builder_trans_gain_db` |
| `aaronia_source_read_sensors` | `spectran_source_get_sensors` |
| `aaronia_endpoints_client_read_sensors` | `spectran_endpoints_client_get_sensors` |
| `FfiSourceInfo::center_frequency` / `span_frequency` / `reference_level` | `center_frequency_hz` / `sample_rate_hz` / `reference_level_dbm` |
| `aaronia_source_get_gps_time(.., double*)` | `spectran_source_get_gps_time_ns(.., int64_t*)` |

The two `read_sensors` are a verb change, not a unit one. `read_` advances a
stream here (`spectran_source_read_samples`); sensors are a snapshot, so they
join `spectran_source_get_capabilities`.

**GPS time changes type as well as name.** `gps_time_ns() -> Option<i64>`, and
`int64_t*` in C, matching `last_timestamp_ns`. The conversion moved into the
library because epoch nanoseconds land near `1.7e18`, where an `f64`'s step is
256 ns — a single `seconds * 1e9` discards tens of nanoseconds the reading
still had. The SoapySDR plugin's own whole/fractional split is deleted.
`GpsState::time` is now `time_s`, and the C function accepts a `NULL`
out-parameter meaning "is there a fix?".

It does **not** improve precision. The device reports `gpstime` as an `f64`,
whose step at present-day epoch values is about 240 ns, and nothing downstream
recovers what was never there. `utils::gps_seconds_to_nanos` documents that
bound and a test pins it against the naive multiply. Across receivers ~240 ns
is ~70 m of ranging uncertainty, so correlate on the per-packet stream
timestamps and keep GPS for disciplining and wall-clock labelling.

`CaptureControl`'s fields gained units without moving its JSON keys: each is
now pinned by an explicit `#[serde(rename)]` rather than derived from the Rust
field name, so a later rename cannot change the wire format by accident.
`tests/wire_contract.rs` asserts those keys, and asserts the vendor
`AARTSAAPI_Packet` mirror still matches its C header field for field.

### Added
- **The stream clock source can be set, not just read.** `device/sclksource`
  selects what disciplines the receiver's clock; a V6 ECO offers `Consumer`,
  `Oscillator`, `GPS`, `PPS`, `10MHz` and three `... Provider` variants. It was
  readable but read-only, and SoapySDR's `setClockSource` merely logged a
  warning telling the operator to change it in RTSA-Suite.
  `SpectranSource::set_clock_source`, `spectran_source_set_clock_source` and the
  plugin's `setClockSource` now write it on both backends — native SDK via
  `ConfigSetString`, HTTP via a `simpleconfig` PUT that is read back to confirm,
  because a `/remoteconfig` PUT naming a block outside the running mission
  answers 200 and changes nothing. A confirmed mismatch is an **error** naming
  the sources the device does offer: being told you are on a reference you are
  not is worse than a failed call. A read-back yielding nothing is reported as
  unconfirmed rather than failed.

  This is what makes cross-receiver correlation possible: lock a fleet to one
  10 MHz / PPS / GPS reference and their per-packet timestamps share a timebase.
  What is *not* possible is a commanded synchronous start — the SDK's C API has
  no set-time and no arm-at-time entry point, so multi-device work is a shared
  reference plus post-alignment on timestamps.

### Fixed
- **A trailing slash in `device_type` no longer produces a malformed open
  string.** The family/mode split asked whether the string contained a slash, so
  `"spectranv6/"` counted as already mode-qualified and went to
  `AARTSAAPI_OpenDevice` verbatim. The mode is now the text after the *first*
  slash, and an empty one means none was given. The ECO was the sharp edge:
  `"spectranv6eco/"` also slipped past the `spectranv6eco/raw` → `iqreceiver`
  remap, so the device was asked for a pipeline it does not have and answered
  with a result code that said nothing about the typo.

  A `device_type` naming no family (`""`, `"/"`, `"/raw"`) is no longer
  completed into a family-less `"/raw"`; it comes back untouched and is refused
  at both points where a device type reaches the SDK. Both guards are needed
  because enumeration runs first, and an empty family simply enumerates to
  nothing — the old path reported "no devices found" and never mentioned the
  typo. `device_family` and `device_open_mode` stay infallible: a typo in one
  field is not a reason to make four accessors return `Result`.
- **An over-wide sample rate no longer reaches the hardware before it is
  refused.** `configure_iq_receiver` checked the IQ-mode constraint as its last
  act, so a rate the receiver clock cannot carry was written to
  `main/centerfreq` and `main/spanfreq` first and rejected afterwards — leaving
  the device holding the misconfiguration the check exists to prevent, and per
  the SDK quietly emitting corrupted samples if anything started the stream.
  The check now runs before the first write.

  It checks against the clock the call *leaves in place*, which is not always
  the one the device holds on entry. Raw mode writes the clock itself, so that
  write is what counts: a V6 left on its 245.76 MHz clock would otherwise pass a
  150 MS/s request that stops being valid the moment this same call drops the
  clock to 92.16 MHz. Every other mode skips that write, so there the live
  setting is the honest number. The read-back after the writes is kept, and is
  what `receiver_clock_hz()` reports. Native SDK only; the HTTP backend already
  validated at the API boundary.

## [v0.9.0] - 2026-09-08

### Added
- **SoapySDR: device sensors.** The plugin exposed one sensor
  (`cumulative_drops`); it now surfaces the device's live telemetry from
  `/healthstatus` — FPGA and frontend temperature, ADC headroom (dB below
  full scale, so a client can raise the reference level before it clips),
  USB and DSP buffer fill, error and overflow rates, GPS satellites and
  position. `listSensors` / `readSensor` / `getSensorInfo`, read through a
  dedicated connection and briefly cached, so polling them during a
  capture neither stalls the sample stream nor costs a fetch per key.
  HTTP backend only: the native SDK's own `AARTSAAPI_ConfigHealth` tree
  reads all zeros in raw-SDK mode — the live telemetry is computed and
  populated by RTSA-Suite, the managing application, not by the raw SDK,
  confirmed by dumping the tree live from a V6 ECO — so over `sdk=true`
  the plugin reports only `cumulative_drops`, which is real and
  client-side. Verified live over HTTP on a V6 ECO.
- **SoapySDR: bandwidth API.** `setBandwidth` / `getBandwidth` /
  `listBandwidths` / `getBandwidthRange`. The device's alias-free
  bandwidth is 0.8x its sample rate; these expose that as SoapySDR's
  separate knob, mapping a requested bandwidth to a sample rate and
  driving the already-verified `setSampleRate` — no new device-write path.
  Verified on a V6 ECO: 15.36 MS/s reports 12.288 MHz, `setBandwidth`
  snaps to a rung.
- **SoapySDR: the native SDK is discoverable.** `find` advertises a
  second `sdk=true` device beside the HTTP one whenever the SDK is
  installed, and `sdk=true` / `serial=` force the native backend instead
  of silently falling back to localhost HTTP. Verified streaming 15.357
  MS/s over the SDK through the plugin from Python.
- **C ABI.** `aaronia_source_read_sensors` (fills a value struct, `NaN`
  for absent — no ownership, nothing to free);
  `aaronia_source_builder_force_source_type` and `aaronia_sdk_installed`,
  the C equivalent of `force_native_sdk`, which C had no way to request;
  and the stateless bandwidth helpers `aaronia_usable_bandwidth_hz` /
  `aaronia_iq_sample_rate_for_bandwidth`. `DeviceSensors` is the Rust type
  behind the first.

### Fixed
- **File playback reported the decompression time as the capture time.**
  A DSPT_IQ-compressed `.rtsa` is decompressed through RTSAFileTool, which
  writes a fresh header stamped with the moment of conversion, so the
  re-opened file reported *now* — a 2020 capture read as 2026. The
  original header's `creation_time`, parsed before compression was
  detected, is now carried across the decompression, and the derived
  start/end fall-backs follow it. Surfaced the first time the fixture test
  ran on a machine with RTSA-Suite installed.
- **The SoapySDR plugin could not load the SDK inside a host that carries
  its own Qt6.** The loader was given `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`,
  which searches the host application's directory first; a GNU Radio
  (radioconda) install holds a different Qt6 build there under the same
  names, and the load failed. It now searches only the DLL's own
  directory, the SDK install root, and System32.
- **The Seify native-SDK test panicked on teardown.** `AaroniaSeifyDevice`
  owns a tokio runtime, and dropping one inside an async context is a
  tokio panic; the test is synchronous now.

## [v0.8.2] - 2026-09-08

The native-SDK backend, validated on a Spectran V6 ECO on Windows 11 for
the first time. Every item below was found by running against the device;
the suite that found them ships as `tests/native_sdk_live.rs`.

### Fixed

- **The SDK library could not load on a stock Windows install.** RTSA-Suite
  PRO puts `AaroniaRTSAAPI.dll` in `sdk\` and its ~23 dependencies (Qt6,
  avcodec, libcrypto, …) in the install root; `LoadLibraryExW` searches
  neither, so detection found the file and the load failed with a bare
  `LoadLibraryExW failed`. The install root is added to the DLL search list
  (`AddDllDirectory`) and the library loaded with the
  `LOAD_LIBRARY_SEARCH_*` flags that consult it — not `SetDllDirectory`,
  which would switch safe search mode off for the whole host process.
- **A V6 ECO was never found.** `init_native_sdk` enumerated the family
  `spectranv6` only; the ECO answers to `spectranv6eco`, so a machine
  holding one reported "No Spectran V6 devices found" with the device on
  the bus. Each known family is now tried, as `detect_device_family`
  already documented.
- **ECO IQ came from the spectrum pipeline at 0.4 MS/s.** The ECO's raw-IQ
  mode was mapped to `spectranv6eco/rtsa`, which is its spectrum pipeline
  (`RawSpectrumEco.cpp`); IQ read from it arrived at ~0.4 MS/s whatever
  rate was asked for. `spectranv6eco/iqreceiver` — the mode Aaronia's own
  `IQReceiverEco.cpp` opens — is used instead. `/raw` also opens on an ECO
  but has no `main/spanfreq`, so it cannot honour a requested rate.
- **The ECO delivered 1.5× the requested rate.** In `iqreceiver` mode
  `main/spanfreq` is a bandwidth and the pipeline streams at 1.5× it —
  every rung exactly, 10 MHz → 15.0 MS/s, 15.36 → 23.04 — up to a
  59.2 MS/s USB ceiling. The request is now translated so the caller gets
  the rate it named on every backend: a 15.36 MS/s request measures
  15.360 MS/s over 153 M samples.
- **Native-SDK loss was invisible.** Packet flags `WARN_DROPPED` and
  `TIME_DISCONTINUITY` were logged at debug level and nothing else, so
  `cumulative_drops()` read 0 through any amount of loss and
  `last_timestamp_ns()` read 0 always. Both, and `take_overrun()`, now
  report the native source's packets. `WARN_INACCURATE` is deliberately
  not an overrun: the ECO's fractional resampler sets it routinely.
- **`sample_rate_hz()` echoed the request on native sources.** It now
  reports the rate the device's packets carry once one has been read, as
  the HTTP backend already did.
- **`read_samples` and `read_samples_dual` returned one packet per call**
  however large `max_samples` was. Both now drain already-queued packets
  until the caller is satisfied, waiting only for the first — and not
  even that when carry-over samples were already handed out, where the
  old code could sleep out the whole poll deadline on a backlog.
- **A `device_serial` in the second family was never found.** Family
  enumeration stopped at the first family holding any device, so a
  machine with both a V6 and an ECO could not select the ECO by serial.
  Every family is enumerated and the serial resolved across them.
- **Python could not ask for the SDK.** `python-aaronia` depended on the
  crate's default features, which exclude the backend, and `aaronia.open()`
  with neither `url` nor `file` pinned to localhost HTTP rather than
  auto-detecting. A `native-sdk` feature and `open(sdk=True, serial=…)` /
  `AaroniaConfig.native_sdk` select it explicitly; a missing SDK is then
  an error, never a silent fallback.
- **A unit test assumed no SDK on the machine.**
  `test_detect_best_source_type_localhost_fallback` asserted the
  localhost-HTTP fallback unconditionally, so `cargo test` failed on any
  machine with RTSA-Suite installed — the one place the backend gets
  tested. It now asserts the actual rule: the SDK when installed, HTTP
  otherwise.
- **The Soapy plugin's Windows build assumed MSVC.** The Rust static-lib
  name is keyed on the compiler now, not the OS; the windows-gnu toolchain
  emits `libsdr_aaronia_rs.a`.

### Added

- `tests/native_sdk_live.rs`: thirteen hardware tests — detection,
  identity, ten open/close cycles, a centre-frequency sweep, mid-stream
  retune, a span-ladder characterisation that records the device-reported
  rate per rung, a steady-state rate check, a soak with drop accounting,
  error-message quality, and the Seify and C-ABI paths.
- `scripts/native-sdk-validate.ps1`: runs the whole matrix on a Windows
  machine with a device.
- `NativeSdkSource::{observed_sample_rate_hz, cumulative_drops,
  take_overrun, last_timestamp_ns}`.

### Measured on a V6 ECO (Windows 11, RTSA-Suite PRO 3.0.3)

Every ladder rung from 3.84 to 49.152 MHz delivers exactly the requested
rate, 3/3 trials each; 61.44 MHz caps at 59.214 MS/s. Steady-state
delivery is 100.0% of the reported rate. The `iqreceiver` pipeline
delivers ~40% of rate for the first ~5 s after start, then settles; the
rate and soak tests warm up past it. The SoapySDR plugin, built with
MSVC against radioconda's SoapySDR, streams 15.357 MS/s over the SDK
into Python; see [docs/VERIFICATION.md](docs/VERIFICATION.md) for the
two limits found on the way.


_Also in 0.8.2 (recorded here on the 0.9.0 pass; these landed across the 0.8.x docs/perf commits and were never restamped):_

### Performance
- **The int16 and float16 IQ decoders are ~23% faster end to end.** Both
  built their output with `Vec::with_capacity` then `push` per sample,
  which carries a capacity check the compiler cannot elide and which was
  blocking vectorisation. Collecting from the slice iterator instead —
  `TrustedLen`, so the vector is sized once — measured 495 to 2433 MS/s
  on the decode loop alone, and 123.5 to 152 MS/s over the whole HTTP
  path including framing and transport. float32 was already a single
  `copy_nonoverlapping` and is unchanged.

  Worth stating what this does not buy: at 605 MB/s the crate is about
  2.5x the fastest a V6 can produce and 6x a WiFi 6E link, so it was not
  the bottleneck before and is not now. What it buys is CPU left over
  for whatever consumes the samples.

### Added
- **`scripts/fake-rtsa-server.py`** serves `/stream` in the real wire
  format at loopback speed, so a decode path can be measured without a
  device or a network. It is how the figures above were taken: over any
  real link the transport dominates and a CPU change is invisible. Its
  docstring carries the caveat that goes with it — over loopback hyper's
  adaptive read buffer never leaves its 8 KiB floor, so kernel time there
  is a property of the harness, not of the crate.

### Documentation
- **`rate_reduction` is time compression, not a sample-rate divider.**
  Five places described it as reducing the rate or optimising bandwidth.
  It thins frames over time — the operation the `waterfall` payload is
  described by — so a continuous IQ stream, having no frames, is
  unaffected: measured at factors of 2, 10 and 64, `sampleFrequency`
  holds at 15,359,988 Hz and the byte rate does not move. That is the
  parameter behaving as specified on a payload it was not meant for.
  `live_stream_rate_reduction_and_scale` had asserted only that packets
  arrived, which is true either way, so nothing caught the wrong
  description; it now pins the IQ behaviour.
- **The stream can be compressed, up to 6.55x, via `format=rtsa`.**
  Captured from RTSA-Suite's own HTTP Client block:
  `GET /stream?format=rtsa&rate_reduction=8&input=main&compression=5&rate_adaption=0`.
  `format=rtsa` streams the file container and is the only format that
  accepts `compression=N`, which applies the file format's own lossy
  codec. The container carries `float32` (`mSampleType` 11, `DSST_F32N`),
  so level 0 is plain float32 with under 1% of chunk overhead — 123.0
  MB/s against 122.9 theoretical at 15.36 MS/s. Against that baseline the
  codec buys 2.74x at level 1, 4.43x at level 5 and 13.10x at level 9;
  even level 1 undercuts plain `int16` while carrying float precision.
  Ratios hold at 3.84 MS/s too.

  HTTPSPEC had documented `format=rtsa` only as the thing a typo falls
  back to — "a completely different wire format rather than an error" —
  and this release had gone on to claim compression was neither offered
  nor useful. Both are corrected. Generic HTTP compression is still not
  available on `/stream` and still would not help (zlib manages 1.07x on
  `float32`); Aaronia's codec wins by being lossy and signal-aware.

  This crate cannot use it for IQ, tested rather than assumed: a real
  compressed payload handed to `Decompressor::decompress` comes back
  rejected as proprietary `DSPT_IQ`, the same wall that stops compressed
  IQ *files*. `format=rtsa` also defaults to `mCompression=1`, so only
  `compression=0` is decodable and that is 20% larger than plain `int16`.
  Spectra should decode, `DSPT_SPECTRA` being documented, but this
  mission has no spectra input to try.

### Performance
- **The control plane is now requested compressed.** `reqwest` gains the
  `deflate` and `gzip` features, so the client sends
  `Accept-Encoding: gzip,deflate` where it previously sent none. Measured
  against the device: `/remoteconfig` 17,432 bytes to 3,299 deflated,
  `/healthstatus` 6,100 to 1,436. Both are read at every device open, and
  `/healthstatus` again on each stream-gap report. No effect on `/stream`,
  which the server does not compress at any level.
- The reader channel's size comment claimed ~157 KiB chunks and ~10 MB of
  queue. Measured against a live server it is 64 KiB for 71% of chunks,
  so the queue is ~4 MB, about 45 ms at the 88 MB/s a WiFi 6E path
  delivers.

## [v0.8.1] - 2026-09-07

### Fixed
- **SoapySDR TX gate read the arguments, not the backend.** It also
  required a compile-time feature no CMake build passed, so no shipped
  plugin could ever report TX. The sink is now built when the constructed
  source's `source_type` is `NativeSdk` — which covers a bare
  `driver=aaronia` that auto-detects the SDK, and correctly refuses when
  a `serial=` open fell back to HTTP because the SDK is not installed.
  New `-DAARONIA_NATIVE_SDK=ON` builds the Rust library with the feature.
- **`hasHardwareTime("")` returned true on the file and native-SDK
  backends**, which never set a timestamp — the 1970 bug the previous
  fix removed from HTTP, relocated. Gated on the backend now.
- **`getAntenna` still hardcoded `RX1`/`TX1`** while `listAntennas` had
  become device-derived, so a V6 in an RX2 mode reported an antenna not
  in its own list. Both now agree; `getClockSource` likewise always
  returns a member of `listClockSources`, and `setClockSource` re-reads
  the device before deciding a request is a no-op instead of comparing
  against a construction-time cache.
- **A trailing slash on the base URL produced `//info`, which the RTSA
  server answers with 404** — every control-plane request failed.
  Stripped in `HttpEndpointsClient::new`.
- **`DeviceHealthSummary::losing_nothing` used exact float equality** on
  counters that decay: a stale 2e-7 errors/s blamed the device on every
  gap report. A 0.5/s threshold now.
- **Device identity was read from the first `info` group in the tree**,
  which on a mission listing the HTTP Server block first reported
  `hardware=HTTP Server`. Lookups anchor to the block owning
  `centerfreq0` / `devstate`.
- **A declared `0..0` range was published as a capability**, leaving a
  GUI that clamps to it unable to tune. Ranges must be finite with
  `min < max`.
- **`enum_options` kept empty entries** (a trailing comma became a blank
  clock source); it filters them, and `enum_values_of` is gone.
- **The sample-rate ladder was capped at 10 rungs** whatever the device
  declared; it is as deep as `decimation0` says
  (`utils::iq_ladder_from_top_n`). `getSampleRateRange` now returns one
  zero-width range per rung instead of a continuous span.
- **`make clean` in the plugin build deleted the shared Rust archive**
  via `BYPRODUCTS`; removed.
- **Overlapping stream-gap health probes could overwrite a newer reading
  with an older one.** Readings carry the drop count they were taken at
  (`StreamStats::device_health_drops`) and never regress.
- **SDK detection only looked in `sdk/`**, so RTSA-Suite 3.0.3 for Linux
  — which ships `libAaroniaRTSAAPI.so` in the install root — was reported
  absent. Both layouts are checked, and an `AARONIA_SDK_PATH` pointing at
  `sdk/` resolves via its parent. Health walker accepts `gpssats`; the
  receive path logs packet warning flags at debug.

### Added
- **`scripts/sdk-container-test.sh`** loads the real SDK library in an
  x86-64 Linux container and runs the crate's native-SDK load test
  against it — no hardware and no x86-64 host needed. Verified against
  3.0.3.16655: `AARTSAAPI_Version()` reports 1.4 and the default Linux
  install path is detected with no environment variable. The nine host
  packages the bundled Qt needs are recorded in SDKSPEC.

### Performance
- **No per-read allocation on the hot paths.** The C ABI and seify reads
  allocated a fresh Vec per call — 512 KiB malloc/free hundreds of times
  a second at full rate; they borrow a scratch buffer held by the source.
  The Python dual-channel read pre-sizes its two vectors.
- `get_device_capabilities` issues its two GETs concurrently, halving
  `Device::make`'s cost and its worst case.

### Documentation
- README and PLUGINS pinned `"0.7"` after the breaking 0.8.0; now `"0.8"`.
  PLUGINS.md's TX section matches the new condition. SDKSPEC's Verified
  Architecture and Qt-dependencies sections carry the 3.0.3.16655
  findings. Two dead CMake debug probes (`test.cmake`,
  `soapy-aaronia/print.cmake`) are gone.

## [v0.8.0] - 2026-09-07

**Breaking:** `StreamStats` gained a `device_health` field, so exhaustive
struct literals over it stop compiling. It is `#[non_exhaustive]` now, with
the new `DeviceCapabilities` and `DeviceHealthSummary`. Only the `futuresdr`
feature exposes `StreamStats`.

### Added
- **The SoapySDR probe reports the attached device, not compiled-in
  constants.** It reads `/remoteconfig` and `/healthstatus` once at open and
  publishes model, serial, firmware version, frequency and gain ranges with
  their steps, clock sources, antenna and the sample-rate ladder. A V6 ECO
  declares 5.5 MHz–8 GHz and −55…+23 dBm; the constants said 10 Hz–6 GHz and
  −100…+10 dB.

  Sample rates come from `status/iqsamples` snapped to an exact
  `receiver_clock / 1.5` rung — new `utils::snap_to_ladder_top`, because the
  reported 61 411 246 Hz is a measurement of a nominal 61 440 000 — then
  halved over `decimation0`'s rungs. `getSampleRateRange` takes its ends
  from that ladder; its old 10 kHz floor sat below the slowest rung.

  New API: `DeviceCapabilities`, `ValueRange`,
  `HttpEndpointsClient::get_device_capabilities`,
  `AaroniaSource::device_capabilities`, and the C entry points
  `aaronia_source_get_capabilities` / `aaronia_source_capabilities_free`.
  Fields are independently optional; a backend that cannot answer falls back
  per field rather than wholesale.
- **A stream gap says whether the device caused it.** `HttpSource` reads the
  device's own per-second loss counters (`status/errors`, `usboverflows`,
  `dsboverflows`) on each gap report. Nonzero: the loss starts at the
  device. Zero: it went missing downstream, in the server's 8 MB outbound
  buffer or on the wire, where a second client is one cause. The read is
  detached — the control-plane timeout is 30 s, and stalling `work()` would
  cause the loss it diagnoses. Also `get_device_health()` and
  `StreamStats::device_health`.

### Fixed
- **Clock source reported as `Internal`, a name the device does not use, on
  hardware locked to an external 10 MHz reference.** `device/sclksource`
  offers `Consumer`, `Oscillator`, `GPS`, `PPS`, `10MHz` and three
  `… Provider` variants. `listClockSources` and `getClockSource` now answer
  from the device; `setClockSource` accepts the current source and warns
  otherwise. `listAntennas` takes its name from `device/devicemode`.
- **A TX channel was advertised on every device, including receivers that
  cannot transmit.** `aaronia_sink_build` allocates unconditionally, so the
  existing `_sink ? 1 : 0` guard was never false and an application failed
  on the first write. TX now needs the new `aaronia_sink_supported()` and a
  `serial=` open with no `url=`/`file=`. The probe reads `0 Tx`. Still not a
  hardware check: a native-SDK build opened by serial against an ECO would
  advertise TX.
- **`--probe` reported `Timestamps: NO` on a device that timestamps every
  buffer.** `hasHardwareTime("")` returned the last timestamp, which is 0
  until a packet arrives — and a probe never streams. It is a capability
  query now. `hasHardwareTime("GPS")` still reports a value, since a fix may
  not exist.
- **The plugin could link a stale Rust archive.** The CMake rule used
  `add_custom_command(OUTPUT …)` with no `DEPENDS`, so cargo was skipped
  whenever the `.a` existed and source edits silently never reached the
  module. It is a custom target now, run every build.
- **Three clippy lints left CI red since v0.7.7** — a collapsible `if let`,
  a needless borrow and a `field_reassign_with_default`, all in code gated
  to Windows and Linux, which a macOS `cargo clippy` never compiles.

### Documentation
- **Several clients on one HTTP Server block, measured.** The block serves
  each connection a full copy and refuses none, so *n* clients cost *n*
  times the egress. Two at 15.36 MS/s ran contiguous; five saturated 2.5GbE
  at 293.9 MB/s and the loss fell on an arbitrary two, a different pair on a
  repeat run. No endpoint counts connections — `/info`, `/healthstatus`,
  `/remoteconfig` and the `/stream` headers were all checked. So a clean
  stream is not evidence of being alone, and a gap is not evidence of
  company.
- **Corrected HTTPSPEC's free-licence claim.** Five clients were served on a
  system holding one HTTP Server block licence: the limit is on block
  instances, not connections to one block.
- **Link requirements, measured over 2.5GbE.** A 2.5GbE table in
  `link_budget` and a requirements section in the README. An ECO 100 needs
  the 61.44 MS/s rung at 245.8 MB/s, past gigabit. The path saturates at
  292 MB/s, 93 % of line rate, so the wire is the limit and not the server;
  and two configurations asking 245.8 MB/s by different routes both
  delivered 244 MB/s, confirming only the byte rate matters.

## [v0.7.7] - 2026-09-06

### Added
- **`link_budget`, so a span the path cannot carry is caught before the
  capture instead of after it.** `required_byte_rate` gives what a span
  costs, `max_sustainable_span` the widest rung a measured rate affords, and
  `measure_link_throughput` measures the path end to end off `/stream` — end
  to end because the bottleneck may be the server, a switch, the air or this
  host's ingest, and the NIC's link speed sees none of them. Measured over
  gigabit: `--span 10M` (15.36 MS/s, 61.4 MB/s) ran contiguous; `--span 20M`
  (30.72 MS/s, 122.9 MB/s) lost 1.84 s of 35 s across 1024 skips.

  The probe discards a 500 ms settle window (`LINK_PROBE_SETTLE`) first.
  Without it a probe *lies*: the server hands over ~0.27–0.35 s of
  pre-connect backlog faster than real time, so counting it reads above the
  true rate and waves through a span that cannot fit. An unreachable server,
  an idle mission or a stream that stops mid-window is an error and never a
  rate, since "0 MB/s" would condemn every span on the ladder.
- **`HttpSource` runs the same check passively and warns once**, on the
  stream it is already reading — no second connection. It names the span,
  its requirement, what was measured and the widest span that would have
  fitted. Complements `DropDetector`; when both fire, the gap warning cites
  the verdict's figures instead of reading as an unrelated second fault.
- **`utils::IQ_RATE_CLOCK_RATIO`, `utils::iq_ladder_from_top`,
  `StreamFormat::iq_bytes_per_sample` and `PacketMetadata::sample_rate()`** —
  names for constants and rules that had been duplicated literals.

### Fixed

The link-budget check, all within this release:
- Judges against the device-reported rate, not the requested one.
  `current_sample_rate`'s 10 % hysteresis meant the builder's 1 MS/s default
  (served by the 0.96 MS/s rung, a 4 % gap against a 2 % tolerance) warned on
  every healthy start. A mid-measurement external retune restarts the meter.
- Counts decoded IQ payload once per sweep rather than raw chunk bytes.
  Per-chunk counting stamped a whole drained batch at one instant, inflating
  the first post-settle sweep; raw bytes also counted JSON headers and any
  spectra sharing the stream.
- A consumer stall no longer dilutes the window — an 8 s stall used to
  average dead time into the sustained rate. The observation crossing the
  boundary is excluded in both directions, and `finish` refuses to answer
  before the window closes or when it observed under half its span.
- A configuration restart re-arms the check; reconnects keep the verdict. A
  parse error in the closing sweep no longer discards a finished measurement.
- The remedy halves down from the device's own rate, so it names a rung the
  device has, and takes its figures from the stream format instead of
  hardcoding int16's. float32 streams are told int16 halves the requirement.
- Rate tracking and the meter key on payload type. A spectra header carries
  no `sampleFrequency`, so it yielded a frame rate that ping-ponged the
  tracker, and its scalars were counted at IQ byte width.
- A failed measurement re-arms instead of retiring permanently; the
  no-verdict state is reserved for configurations that cannot be measured.
- `measure_link_throughput` refuses windows under `MIN_PROBE_WINDOW`
  (100 ms) and takes the capture's own `StreamParams` and settle window.

Streaming and parsing:
- `rate_reduction(0)` is refused with `Error::Config` at all three entry
  points (new `StreamParams::validate`); it used to reach the server.
- One framing implementation, `scan_packet_header`, shared by the parser and
  the probe's sniff. They had disagreed on resync, and the old scan was
  quadratic in brace-dense garbage — 256 KiB of `{` took 20 s of a tokio
  worker.
- An HTTP source starts again after `stop_streaming`; a SoapySDR
  deactivate/activate cycle used to fail.
- An undecodable packet is skipped instead of wedging the stream and growing
  the buffer without bound. `HttpSource` resets parser and drop detector on
  every reconnect.
- `read_samples` returns a partial block on timeout instead of losing it — an
  unflagged gap through the C and Python APIs.
- `IqPacket.sample_rate_hz` reports the streamed rate, not the requested one.
- The shared client builder no longer pins HTTP/1.1, so ALPN negotiates over
  `https://`, with HTTP/2 adaptive flow control — hyper's default 2 MiB
  window would otherwise have been measured and blamed on the path.

RTSA files, native SDK and API surface:
- `mSampleSize` counts values per sample, not bytes. Used as a byte stride,
  a second partial chunk read landed mid-sample and spectra returned one
  scalar per spectrum.
- A negative DSFT stream offset no longer overflows the header search;
  `seek_to_sample` works on reverse-order files; spectrum decompression caps
  its output size from packet metadata.
- The native SDK is shut down by the last client, not the first —
  `AARTSAAPI_Shutdown` is process-wide, and each source and sink called it
  from its own `Drop`.
- A bare `spectranv6eco` opens `spectranv6eco/rtsa`; the ECO has no `/raw`.
- Native SDK: `aaronia_source_read_samples_timeout` honours its deadline (it
  polled up to 500 ms regardless); spectra reads honour the packet stride; an
  SDK call returning no object is an error, not a null pointer; a second
  device open on a live source is refused; the device closes on drop.
- The remote-config licence probe writes the discovered block, so it finds
  `reflevel0` in a V6's receiver block and can report `Active` — it always
  answered `NotLicensed`.
- `HttpSource` built outside a Tokio runtime errors at build rather than
  panicking inside `init()`.
- `aaronia_get_error_message` takes an `int` and answers unknown codes, where
  an out-of-range enum was undefined behaviour. C callers are unaffected; a
  Rust caller passes `code as i32`.
- `HttpSink` clamps `buffer_size(0)` to one; a quiet dwell in hop mode is an
  empty read, not an error counted toward the source-dead bailout; the first
  packet after a failed initial connection is not flagged as an overrun;
  seify reports the observed rate over the ladder's 120 kS/s floor.
- Clippy passes on Rust 1.98 (`chunks_exact_to_as_chunks`, eight sites).

### Changed
- **Byte-rate helpers answer `Option<f64>`, never a `0.0` sentinel** —
  `required <= measured` on a garbage rate read "fits", a convention every
  comparison site had to remember. `StreamFormat::iq_bytes_per_sample` is
  `Option<usize>` (`None` for JSON) for the same reason. New
  `max_sustainable_sample_rate_below` anchors a remedy to the device's rate.
- **The verdict is data, not just a log line.** `LinkBudgetVerdict` is
  published as `StreamStats::link_budget`, so a GUI or orchestrator can
  auto-narrow a span without scraping logs, and `LinkBudgetVerdict::judge` is
  its one producer, so the struct's invariants hold by construction.
  `StreamFormat::CAPTURE_DEFAULT` replaces three separately written `Int16`
  literals.
- **One copy each of the RTSA client plumbing.** Construction, auth,
  base-URL validation, `/stream` query serialization and status-to-error
  mapping had hand-rolled duplicates in the probe — five drift risks, and the
  three reqwest clients had already drifted to three setting subsets.
- **`HttpSource`'s stream-open failure is `Error::Http { status, context }`**,
  the variant the rest of the crate returns. Code matching the old
  `Error::Protocol("Stream endpoint returned error: …")` text needs updating.
- `work()`'s output copy is two bulk `copy_from_slice` calls over the deque's
  contiguous halves instead of a `pop_front` per sample.

### Performance
- The parser drops an over-cap payload as it arrives instead of buffering it;
  uncompressed spectra decode without a copy; spectra file reads decode in
  place; the C API reserves the caller's length before a read;
  `sample_rate_hz` is an atomic load, so stamping every packet takes no lock.

### Documentation
- **The HTTP transport measured on WiFi 7.** `curl` on `/stream` sustains
  ~75 MB/s (0.6 Gbit/s) station to station at a 2.4 Gbps PHY — both ends on
  air halves the medium — and the figure is identical for all three wire
  formats, so the encoding is not the limit. Two parallel connections
  aggregate *less* (63.9 against 74 MB/s), so one connection is optimal.
  Against that, the crate's framing-plus-decode path measures ~3 GB/s and the
  individual decoders 0.8–10 GS/s: fortyfold headroom, never the bottleneck.
  At 4 bytes a sample the link buys ~19 MS/s — the 15.36 rung fits, 30.72
  does not, and full span needs a wired path. Two ignored throughput-meter
  tests keep the numbers re-measurable in one command.
- README and PLUGINS pinned `sdr-aaronia-rs = "0.6"`, a major behind the
  crate, so nothing they described resolved. Now `"0.7"`.
- `cumulative_drops` counts client-detected timestamp gaps; four docs called
  them server-reported drops. Bandwidth figures use the 61.44 MS/s top rate
  rather than the 92 MHz clock.

## [v0.7.6] - 2026-08-15

All of this is the FutureSDR `HttpSource` block (the `futuresdr` feature),
whose streaming path turned out to be losing most of the stream. Found and
measured against a live SPECTRAN V6 ECO running a 49 MHz survey.

### Added
- `iq_sample_rate_for_decimation_index`, `decimation_index_for_rate` and
  `decimation_index_for_bandwidth` in `utils`: the RTSA "Span" enum (`Full`
  … `1 / 512`) mapped onto the sample-rate ladder and back, so a requested
  span becomes the index the device takes.
- `HttpEndpointsClient::apply_capture_config` — retune via `/remoteconfig`
  with read-back confirmation — plus `find_block_name_with_field`, which
  discovers the receiver block by the field the write targets rather than
  assuming its category.

### Fixed
- **The sample buffer guillotined every packet bigger than itself.** With
  capacity fixed at `buffer_size * 2`, a device sending 49k-sample packets
  into a 16384-sample capacity lost ~75 % of every packet before the
  consumer saw any of it. Measured live: 61.4 MS/s at the device, 0.33 MS/s
  reaching the pipeline, digital decode unable to hold frame sync. Capacity
  now floors at four times the largest packet observed.
- **The initial tune could claim success while the device never moved.**
  `/control` answers `success=true` whether or not a block applies the
  command. The start-up tune now writes `centerfreq0`, `decimation0` and
  `reflevel0` via `/remoteconfig` to the block found by walking the config
  tree, reads them back and warns about anything that did not take. Where no
  such block exists it falls back to `/control` and says the result is
  unverified. The tune is one-shot, so a restart after an external retune no
  longer re-pushes a stale target.
- **Launching an app no longer overwrites the operator's gain.** The
  builder's reference level was pushed on every start; it is optional now
  and left untouched unless set.
- **`work()` spun.** The runtime ran it whenever the output port had any
  room — 106,000–390,000 calls a second averaging 14 free samples each,
  burning ~60 % of a core and starving the downstream block. The port now
  requires a worthwhile block of room; call rate dropped to ~14/s.
- The refill loop kept iterating through its 50 ms idle sleeps when the
  channel was empty, holding buffered samples for up to 800 ms. It flushes
  immediately and sleeps only with nothing to flush.
- A parse error mid-stream reconnected without reaping the reader task,
  which on a stalled socket holds a server connection open.

### Changed
- **The HTTP socket is drained by a dedicated task**, not inside `work()`.
  Reading it only when the scheduler ran the block capped throughput at a
  tenth of what `curl` pulls from the same endpoint. A background task now
  pushes chunks into a bounded channel (~10 MB) whose fill is the
  backpressure point: consumer falls behind, channel fills, reader blocks,
  TCP flow control stops the server. Measured at 49 MHz span: 1.8 → ~7–9
  MS/s. The ceiling is the link (~57 MB/s ≈ 14 MS/s as float32).
- Buffer-overflow drops are counted and logged geometrically rather than per
  occurrence — 5040 log lines in 25 seconds at wide span, for one fact.
- File playback decodes little-endian cf32 straight into the sample buffer;
  the per-sample decode remains for big-endian hosts, with a round-trip test
  pinning the two to identical output.

## [v0.7.5] - 2026-08-13

### Added
- **`scale` on the Python config and `aaronia.open()`**, the integer encode
  multiplier for the `I16` wire format. Rust, the C API and the SoapySDR
  plugin all had it; Python did not, leaving no way out of the trap below.
- **`scripts/validate-iq-live.py`**, an end-to-end check that the samples an
  application receives are the ones the device sent. Every wire format must
  decode to the same spectrum, the Python and SoapySDR paths must agree, and
  a known transmitter must land where it should. Against a live server it
  places a NOAA carrier within 312 Hz of 162.400 MHz and on the correct side
  of zero — the one check that catches transposed I and Q.

### Fixed
- **`format="I16"` silently discards weak signals at the default scale.**
  The server sends `round(value * scale)`, so the step is `1 / scale`, and
  the default 16384 gives 6.1e-5 — coarser than a quiet band's noise floor.
  Measured: **68 % of int16 samples came back exactly zero** where float32
  had none. At `scale=1e6` the zero fraction was 0.0 % and the amplitude
  matched float32.

### Changed
- **The Homebrew formula is no longer a release asset**, but the
  `homebrew-formula` workflow artifact. Homebrew 4 cannot install from a
  formula URL, so on the release page it was a file no user could act on.
  Checksums are still rendered against the published archives.

### Documentation
- **Wire format is a throughput decision, and the default is the expensive
  one.** At 15.36 MS/s over a LAN float32 needs 123 MB/s: measured, it
  delivered 6.5 MS/s with 290 drops, while float16 and int16 both delivered
  15.1 MS/s. The Python README carries the numbers.
- **What the 80 % usable-bandwidth figure is.** RTSA declares exactly
  0.8 × Fs as the packet's frequency range at every rate — checked at 61.44,
  15.36, 7.68 and 3.84 MHz — and every sample still arrives, so an FFT spans
  the whole rate while only that 80 % is flat and calibrated. Sweeping a V6
  ECO's own noise floor confirms it: flat within 0.5 dB across 0.80 of the
  rate at 15.36 MHz and 0.89 at 7.68 MHz, and at full span the analog filter
  is ~1 dB down by the declared edge — which is where Aaronia's 44 MHz
  data-sheet figure comes from, against the 49.152 MHz the device declares.
  To see N Hz of spectrum, sample at N / 0.8.
- **The READMEs stated the V6 ECO's ladder as if it were every device's.**
  61.44 MHz halved to 120 kHz is measured and true for an ECO; a full V6
  selects its receiver clock and starts higher. The Python, SoapySDR,
  quickstart and applications docs now say whose ladder it is, as does
  `iq_sample_rates`. The SoapySDR README gained a Sample rates section.
- The same sweep caught universal-sounding claims that are one device's
  measurements, in `unified_source`, HTTPSPEC's `/control` span note and the
  0.8 ratio. `seify_impl`'s range is capped at 61.44 MHz for the same reason
  and says so: seify has no device handle there to ask for better.
- SDKSPEC gave the eco family's clock as 61.44 MHz in a second place. It is
  92.16 MHz; 61.44 MHz is the top IQ rate.

## [v0.7.4] - 2026-08-12

### Fixed
- **The SoapySDR plugin ignored an unrecognised `format=` silently.** A
  device string carrying `format=int16` — the wire name rather than the
  plugin's `I16` — streamed the default format while claiming otherwise. It
  warns and continues now. The server behaves worse: an unrecognised
  `format=` on `/stream` serves the RTSA file format with HTTP 200 rather
  than an error, so a typo changes the wire format entirely. `raw16`, which
  Aaronia's Qt reference client sends, is a working alias for `int16`.

### Documentation
- Checked Aaronia's V6 remote control notes (rev 4, May 2026) against the
  hardware. `/remoteconfig` enum fields take an index as well as a label;
  one `simpleconfig` PUT can carry several groups, and groups other than
  `main` work; a PUT naming a block not in the mission returns 200 and
  changes nothing, which `simple_remote_config` now warns about since it
  reported `Ok(())` for a write that did not happen. In the config-tree form
  the receiver name is ignored — the write is routed by `config.name`.
- Documented loading a mission over `/control`, and that every `/control`
  payload needs its `type` or the server answers `400`. Loading a mission is
  deliberately not exposed: swapping the mission under a running capture
  should be a caller's decision, not a side effect.
- RTSA-Suite has no status endpoint; Aaronia's own liveness check reads the
  `404` from `/api/status` as proof the server is up.
- **What "Full" means on a full V6 is unresolved.** A V6 ECO follows the
  SDK's `spanfreq <= receiverclock / 1.5`, measured. Aaronia's Remote Config
  screenshots show a full V6 at a 92 MHz clock delivering 92.16 MHz of IQ
  samples per second at span "Full" — the clock itself.
  `iq_sample_rates_for_clock` may therefore understate the top of the ladder
  by 1.5× for a full V6 at a non-default clock; it says so now.
- HTTPSPEC contradicted itself on the Remote Config licence. A live
  unlicensed system accepts writes, re-confirmed for centre frequency,
  decimation, reference level and the preamplifier.
- SDKSPEC gave the V6 ECO's receiver clock as 61.44 MHz, which 0.6.2
  corrected in code to 92.16 MHz. 61.44 MHz is the ECO's top IQ rate.
- **A marker stream is not a categories packet**, which the previous draft
  of this entry got wrong. Aaronia's example declares `payload: "spectra"`,
  and spectra samples are a 2D array, so its nesting is correct. Its three
  frequency fields are all zero, so the category names and ranges are the
  only description of what the numbers mean.
- Folded in Aaronia's endpoint specification (rev 11). `/control` takes PUT
  only, and a command reaches every block that understands it unless
  `receiverUUID` or `receiverName` scopes it. Per-type settings are listed
  in full, including `deviceconnect` and `camera`, which this crate does not
  model; zones cannot be configured remotely. The server drops data once its
  outbound TCP buffer passes 8 MB, the mechanism behind most unexplained
  gaps. `/healthstatus` is organised as `info`, `status`, `health`,
  `settings` and `components`.
- **`status/iqsamples` is the native rate, not the delivered one.** It held
  at 61.44 MHz while the same device delivered 15.36, then 7.68, then
  61.44 MS/s. Read `sampleFrequency` from packet metadata instead.
- One HTTP Server and one HTTP Client instance are free; additional
  instances are licensed separately, as are Stream Merger and Stream
  Splitter. **This entry originally read that a second concurrent client
  meets the limit — corrected in v0.8.0**, where five simultaneous clients
  were served on a one-block licence. The limit is on block instances in the
  mission graph, not connections to one block.

## [v0.7.3] - 2026-08-12

### Fixed
- The Windows leg of the new module load check could not run: vcpkg's
  SoapySDR port ships no `SoapySDRUtil`, so the check failed rather
  than verifying anything, and 0.7.2 published no release archives.
  Where the tool is absent the packaged DLL is now loaded directly,
  which still catches a module whose dependencies do not resolve away
  from the build machine.

## [v0.7.2] - 2026-08-12

### Fixed
- **The published macOS SoapySDR module would not load, on any Mac.**
  `dlopen` failed with "symbol not found in flat namespace" for a Rust
  vtable entry that the linker had itself defined and localised in the
  same image. SoapySDR's installed CMake export lists `-flat_namespace`
  in the imported target's interface, so it reached the end of every
  module's link line and forced flat-namespace binding; the module
  links directly against libSoapySDR and does not need it. Removing it
  takes the module from 5670 flat-namespace binds to none, so the
  failure cannot recur rather than depending on a linker version — some
  hit the defect and some did not, which is why local builds worked.
  Every 0.5.x, 0.6.x, 0.7.0 and 0.7.1 macOS archive is affected; the
  Linux and Windows modules are not.
- **The packaged module's load check ran on Linux only**, which is how
  the above shipped for as long as it did. It now runs on all three
  platforms at release time, and CI builds and checks the plugin on
  macOS as well as Linux. Both check the reported text: `--check` exits
  0 even when the driver failed to load.

### Documentation
- The Linux module needs glibc 2.38 or later, so it does not load on
  Ubuntu 22.04 or Debian 12. Said so in the plugin README.

## [v0.7.1] - 2026-08-12

An incomplete fix for the macOS module, superseded by 0.7.2. Like
0.7.2, it reached crates.io and PyPI but published no release archives,
because the new load check refused to ship a macOS module that would
not open. Its crate and wheels are sound and identical in content to
0.7.3.

## [v0.7.0] - 2026-08-12

### Added
- **`aaronia.open()`, block iteration and context-manager support in
  Python.** The shortest working program is now three lines. `open()`
  takes the URL, frequency and either an exact `rate` or the
  `bandwidth` you want covered, connects, and starts streaming;
  `for block in src.blocks(65536)` ends when the source runs out
  instead of raising; and `with` stops the stream even when the body
  fails, raising a failed teardown only if the body itself succeeded.
  The old config-object path is unchanged and still the way to reach
  every option.
- **`aaronia-doctor`, a command that checks an RTSA server.** It reports
  whether the server answers, whether the mission has an input carrying
  IQ, and what rate the device is running, and prints the fix for each
  failure. The same checks are available as `aaronia.diagnose(url)`,
  which returns `(ok, message, fix)` tuples, bounded at 20 seconds so a
  stalled server cannot leave it waiting. Every failure it names is one
  that otherwise shows up as a timeout with no explanation.
- **`aaronia.sample_rates()` and `aaronia.sample_rate_for_bandwidth()`**,
  exposing the crate's rate ladder to Python so a program can ask for a
  rate the hardware will actually run.
- **`Error::StreamClosed`**, separating "the stream ended" from "a read
  failed". Both used to arrive as `Error::Protocol`, so a consumer
  could not tell a capture that finished from one that was cut short.
  Rust code matching on `Error::Protocol` for the closed-stream case
  needs the new variant instead; the enum is `#[non_exhaustive]`, so
  existing wildcard arms keep compiling. In Python the matching
  exception is `AaroniaStreamClosed`, a subclass of
  `AaroniaConnectionError`, so existing handlers are unaffected. It is
  what lets `blocks()` end a loop on a finished stream while still
  raising on a timeout or a transport failure, which would otherwise
  make a truncated capture look like one that simply ran out.
- **An installer in every SoapySDR release archive.** `install.sh`
  (`install.ps1` on Windows) finds SoapySDR's module directory, clears
  the macOS quarantine flag, copies the module in, and confirms it
  loads. It prints instructions rather than guessing when SoapySDR is
  missing.
- **A Homebrew formula for the SoapySDR plugin**, in
  `packaging/homebrew`. The release workflow renders it against the
  published archives, checksums included, and attaches it to the
  release, so updating a tap is a copy.

### Fixed
- The SoapySDR application guide still listed the old invented sample
  rates for GQRX. It now describes the real ladder.

## [v0.6.2] - 2026-08-12

## [v0.6.1] - 2026-08-12

### Fixed
- **The SoapySDR plugin advertised sample rates the hardware cannot
  produce.** Seven of the ten rates it listed, 1, 2, 5, 10 and 20 MHz
  among them, do not exist on the device, which runs at 61.44 MHz
  divided by a power of two. Applications build their rate dropdowns
  from that list, so choosing 10 MHz ran the device at a different rate
  while the application went on displaying 10. The list is now the real
  ladder, 61.44 MHz down to 120 kHz, and `setSampleRate` snaps to the
  nearest one and logs when it has to.
- **The crate reported the requested sample rate rather than the one in
  use.** The device adjusts a rate it cannot produce, so
  `get_source_info()` described a capture that was not happening. HTTP
  sources now report the rate, centre frequency and usable bandwidth
  from the stream's own metadata once packets arrive.

### Added
- `iq_sample_rates`, `usable_bandwidth_hz`, `nearest_iq_sample_rate` and
  `iq_sample_rate_for_bandwidth` in `utils`, with the constants
  `IQ_CLOCK_HZ` and `USABLE_BANDWIDTH_RATIO`. The device samples at
  61.44 MHz divided by a power of two and delivers 0.8 of that as
  alias-free bandwidth. Callers were deriving their own rates from
  guesses, so the relationships now live in one tested place. Wanting
  8 MHz of spectrum needs 10 MHz of sampling, and
  `iq_sample_rate_for_bandwidth` returns the 15.36 MHz that provides it.
  `iq_sample_rates_for_clock` covers devices whose receiver clock is not
  the default: a V6 ECO has a fixed clock and gives the measured ladder,
  while a full V6 can select a faster one and reach further. Aaronia's
  samples set `device/receiverclock` to "92MHz" or "245MHz"; only the
  default has been checked against hardware.

### Added (native SDK)
- **Device-family auto-detection.** `detect_device_family` and
  `open_detected_device` try each known family in turn, so an ECO owner
  no longer has to know that the default `spectranv6` will not find
  their device and that `spectranv6eco` is the string they needed.
- **`read_spectra`**, with the stream index taken from the open mode
  rather than assumed. `spectranv6/raw` carries spectra on stream 2 and
  IQ on stream 0; every other mode uses stream 0. Hardware-unverified.
- **`receiver_clock_hz`** on the native source, and
  `spectranv6eco/rtsa` added to the known open modes. The clock sets the
  rate ladder's ceiling, so callers that need to know which rates exist
  can now ask instead of assuming.

### Fixed (native SDK)
- **The V6 ECO's fixed receiver clock was recorded as 61.44 MHz.** It is
  92.16 MHz: an ECO streams at 61.44 MHz sampling, measured against real
  hardware, and the constraint checked at configuration time is
  `span * 1.5 <= clock`. The old value rejected every span above
  40.96 MHz, including the device's own maximum.
- **Dual-channel capture selected the wrong mode and would have
  returned corrupted samples.** `RxChannel::Rx1And2` wrote
  `device/receiverchannel = "Rx1+Rx2"`, which delivers the two inputs as
  two independent streams at indices 0 and 1. This crate reads a single
  stream and deinterleaves it, which is the contract of the other mode,
  `"Rx12"`. On a two-input V6 the result would have been Rx1's samples
  split into two bogus channels, with no error anywhere. It now writes
  `"Rx12"`. Aaronia's `RawIQ2RX` and `RawIQ2RXInterleave` samples
  demonstrate one mode each. Still hardware-unverified.
- **Sweep mode set the wrong resolution-bandwidth key.** It sent
  `main/rbw`, which no Aaronia sample uses; the key is `main/rbwfreq`.
  Checked against Aaronia's published `SweepSpectrumEco` sample, which
  also confirms `main/startfreq`, `main/stopfreq`, `main/reflevel` and
  the `spectranv6eco/sweepsa` open string that this crate already used.
  The sweep path remains hardware-unverified.

### Documentation
- **GPS time needs GPS switched on, and the crate does not do it.**
  Devices ship with `device/gpsmode` disabled, so `get_gps_time` would
  return `None` indefinitely and appear broken. Aaronia's `GPSTime`
  sample sets `device/gpsmode` to "Location and Time" and
  `device/sclksource` to "GPS Provider" before starting the device;
  `get_gps_time` now says so.
- Documented what `/control`'s `frequencySpan` actually means. It is a
  request for usable bandwidth, not a sample rate: the device picks the
  rate whose alias-free span is nearest, so 2.5 MHz yields 3.84 MHz and
  10 MHz yields 15.36 MHz. Values on the rate ladder round-trip exactly,
  which is why the field looks like a sample rate in ordinary use.
  Verified across nine requests on a V6 ECO.

## [v0.6.0] - 2026-08-11

Reliability and documentation release. The HTTP backend now handles a
server that is still starting up and a stream that drops mid-session.
The documentation now says which features have been tested on real
hardware and which have not.

### Breaking
- `AaroniaConfig` has two new public fields, `read_timeout` and
  `auto_reconnect`. Struct-literal construction needs updating. The
  builder methods are unchanged.
- Dropped HTTP streams now reconnect by default. Previously a dropped
  stream ended the session and every later read failed. Reads can now
  block for up to about 8 seconds while reconnecting. Call
  `auto_reconnect(false)` for the old behaviour.
- SoapySDR plugin downloads are now per-platform archives named
  `SoapyAaronia-<version>-<os>-<arch>.tar.gz`, or `.zip` on Windows.
  The bare `.so`, `.dll` and `.dmg` files are gone. Scripts that
  download them by name need to unpack the archive instead.

### Added
- **Connect retry.** Reaching the server now retries transient failures
  up to 4 times over at most 10 seconds. A `*.local` hostname often
  refuses the first connection while mDNS resolves, which used to look
  like the server was down. Client errors still fail immediately.
- **Automatic stream reconnection** (`auto_reconnect`, on by default).
  The reader reopens the stream up to 5 times, re-applies the current
  tuning, and marks the first packet after the gap as an overrun.
  Re-applying tuning matters because a restarted server returns to its
  mission's frequency, which would otherwise stream the wrong band
  unnoticed. The retry budget resets only after a connection survives
  30 seconds, so a server that accepts and immediately hangs up cannot
  reconnect forever. Also available through
  `aaronia_source_builder_auto_reconnect` and the SoapySDR argument
  `reconnect=0|1`.
- **Configurable read timeout** (`read_timeout`, default 30 seconds),
  replacing a hard-coded value. Available on both builders, as a Python
  property, through `aaronia_source_builder_read_timeout_us`, and as a
  `read_timeout=<seconds>` SoapySDR argument. `read_samples_deadline`,
  which the SoapySDR and seify paths use, still takes its deadline from
  the caller.
- `DropDetector::resync()` clears the packet-timing history but keeps
  the counters. `reset()` clears both, which would make the running
  total jump backwards after a reconnect.
- **Python type stubs.** Editors and type checkers now understand the
  module.

### Fixed
- **Channel hopping could stall for up to 30 seconds.** The hop loop
  waited for a full block of samples, far longer than a 20-40 ms dwell,
  so a slow server starved the remaining hops. It now stops waiting at
  the dwell deadline.

### Documentation
- **The README says what has been tested on hardware.** Each feature is
  marked live-verified, verified manually, mock-tested, or
  hardware-unverified. Transmit, dual-channel and the native-SDK paths
  have never run against a device.
- **New quickstart** (`docs/QUICKSTART.md`) covering RTSA-Suite mission
  setup, which everything depends on and nothing documented: adding the
  HTTP Server block, connecting the device output to it, checking it
  with `curl`, and the mistakes that cost the most time.
- **New application guide** (`docs/APPS.md`) for SDR++, GQRX, GNU Radio
  and SoapySDR from Python. It explains that the single `REF` gain
  element is a reference level in dBm, so raising it reduces
  sensitivity.
- **New usage guide** (`docs/USAGE.md`) holding the worked examples that
  were 60% of the README. They are compiled as doctests now, so they
  cannot fall out of date. The README is down from 516 lines to 291.
- **Install instructions for the prebuilt SoapySDR plugin.** Releases
  always attached built modules, but the README only explained building
  from source.

### Release
- Release archives now carry the module, install instructions and the
  licence, and their names state the version, OS and architecture.
- The Linux module ships stripped of debug symbols, 19.1 MB down to
  15.4 MB. The rest is statically linked Rust, not symbols. The release
  job checks the stripped module still loads before publishing it.
- GitHub releases now use this file's entry for the tag as their
  description, with the generated commit list below it.

## [v0.5.1] - 2026-08-11

### Fixed
- **Retuning silently did nothing on real hardware.** The `/control`
  endpoint only applies a frequency change when `frequencyCenter` and
  `frequencySpan` are both present. Sending one of them returns
  `{"success":true}` and is ignored, so `set_center_frequency` reported
  success while the device kept streaming at its old frequency. This
  affected hop mode and the SoapySDR, seify and Python retune paths. All
  of them now send the full set of values, and `configure_capture` warns
  when given a partial one. Reference-level changes were unaffected;
  they apply on their own.
- Corrected the documents that blamed this on the Aaronia "Remote
  Config" licence. Retuning uses the licence-free `/control` endpoint;
  the licence only gates `/remoteconfig` writes.

### CI
- Clippy now runs across the whole workspace. The `python-aaronia`
  member was never linted and had accumulated 12 errors.

## [v0.5.0] - 2026-08-11

Adds Python bindings, a SoapySDR plugin, transmit support and GPS time,
alongside verification of the RTSA file format against the vendor
specification. Receive paths were tested against real hardware.
Transmit and dual-channel paths were not, and are marked as such in the
documentation.

### Breaking
- `RtsaMetadata` lost `device_name`, `stream_sample_rate` and
  `stream_center_frequency`, and `RtsaSource::stream_info()` returns a
  3-tuple. Those fields came from a file layout no real capture uses and
  were always `None`.
- `SdkConfig` and `AaroniaConfig` gained a public `receiver_channel`
  field, which breaks struct-literal construction.
  `NativeSdkSource::configure_iq_receiver` takes the channel as a fourth
  argument so retunes keep it.

### Added
- **Python bindings** (`python-aaronia`), published to PyPI: abi3
  wheels for CPython 3.9 and later, typed exceptions, live retuning, and
  single-copy reads into NumPy or PyArrow. Blocking calls release the
  GIL, so other Python threads keep running.
- **SoapySDR plugin** (`soapy-aaronia`): receive streaming in CF32 and
  CS16, honoured timeouts with partial reads, safe retuning while
  streaming, and device arguments for URL, file, serial, frequency,
  rate, reference level, wire format and RX channel.
- **Transmit support** through the native SDK, via `UnifiedSink` and the
  `aaronia_sink_*` C API. Hardware-unverified, and unavailable outside
  Windows and Linux.
- **GPS time** through `get_gps_time`, native SDK only.
- **Receiver channel selection** (`Rx1`, `Rx2`, `Rx1And2`) and true
  dual-channel capture through `read_samples_dual`. A read-mode latch
  stops single- and dual-channel reads being mixed by accident.
- `StrmChunk::capture_start_offset`, an undocumented field in RTSA files
  identified as the capture start. Reported time spans now match the
  recorded data.
- `scripts/ci-local.sh`, which runs CI's checks locally, including a
  Linux VM step covering the OS-gated native-SDK code.
- Property tests: opening arbitrary bytes as an RTSA file must never
  panic.

### Fixed
- RTSA chunk parsing corrected against the vendor specification and real
  captures: chunk padding and tail offsets, fixed field sizes, the STRM
  layout, enum numbering, and end-time treated as a duration.
- Compressed spectra chunks now report an error instead of returning
  compressed bytes as if they were samples.
- Native SDK: a corrupt packet no longer blocks every later read, and
  buffers are flushed when streaming stops.

## [v0.3.5] - 2026-08-06

Documentation release. Every Markdown file was checked against the code
and corrected. No API changes.

### Changed
- DESIGN.md, the README, CONTRIBUTING and the three specifications in
  `docs/` corrected against the implementation, with explicit notes
  where only hardware can settle a question.
- Clarified that HTTP retuning uses the licence-free `/control`
  endpoint.
- Examples cleaned up. `http_iq_quickstart` takes the server URL as an
  argument instead of hardcoding a private hostname.
- Five tests that asserted nothing now assert something.

### Fixed
- Stale comments about symbol counts, renamed tests, and inverted
  `?scale=` semantics.

## [v0.3.4] - 2026-07-31

### Fixed
- **Native SDK: the end of every oversized packet was discarded.** The
  reader copied out only what the caller asked for, then released the
  whole packet back to the SDK. The SDK chooses its own packet size, so
  everything past the request was lost. This left holes in the IQ
  stream, which breaks the phase continuity that downstream correlation
  and frequency tracking depend on. Extra samples are now kept and
  returned by later calls.
- **Native SDK: a zero-sized read destroyed a packet.** It now returns
  immediately.
- **Transmit bursts were scheduled at the Unix epoch.** The FutureSDR
  sink set every burst's start time to zero, against the device's own
  master clock. Timestamps now come from the master clock, falling back
  to immediate dispatch when it cannot be read. Hardware-unverified.
- **`http_source` reported a buffer capacity it did not enforce.** With
  a buffer size of zero, a consumer computing a fill ratio divided by
  zero.
- **Diagnostic previews could panic on non-ASCII text.** They cut
  strings at byte offsets, so one accented character in a mission name
  was enough.

### Changed
- `cargo clippy --all-targets` compiles on a default checkout again.
- `SdkConfig::timeout` and `SdkSinkConfig::timeout` documented as
  inert. Nothing reads them. They are kept because they are public.

## [v0.3.3] - 2026-07-31

### Fixed
- **A chunk scan could loop forever** on a file whose signature was
  missing, reachable by opening an untrusted file.
- **A failed configuration probe left the device 1 dB off.** The restore
  now runs on every exit path.

## [v0.3.2] - 2026-07-13

### Added
- `DwellAdvice::channel_override` is honoured, and hop mode no longer
  requires the Remote Config licence.

## [v0.3.1] - 2026-07-11

### Fixed
- **Decompression rejects an out-of-range compression factor** instead
  of overflowing on it. The value can come from a network packet, so a
  corrupt header could previously cause a panic.
- **Decompression truncates over-long coefficient streams**, having
  previously only padded short ones.
- **The capture thread is panic-guarded**, so a panic is logged instead
  of killing the thread silently.
- **HTTP overrun detection reaches `IqPacket::overrun`.** Hop and
  single-channel modes report real overrun status instead of always
  `false`.
- **The C API sample copy is bounds-checked** against the source length
  as well as the caller's capacity.
- Raised the `orecchiette-sdr-source-rs` floor to 0.1.2.

## [v0.3.0] - 2026-07-11

### Removed
- **Breaking: the `file_performance` module is gone**, along with the
  `memmap2` dependency. This memory-mapped reader was never used by the
  crate's actual file path and had no callers. `RtsaSource` covers the
  same needs through buffered I/O.

### Fixed
- A misplaced doc comment marked `with_shared_stats` a no-op when it is
  not.
- `HttpSink` counts a batch as dropped when its sender task has died,
  not only on a failed push. It also stops that task on drop.

### Changed
- The last four native-SDK methods that hand-rolled error checks now use
  the shared path, so failures carry structured errors.
- Shared device-type parsing extracted out of `SdkConfig` and
  `SdkSinkConfig`.

## [v0.2.6] - 2026-07-10

### Added
- **Transmit through the native SDK** (`SdkSink`, `SdkSinkConfig`) with
  FutureSDR integration, matching the receive path.
- `examples/native_sdk_transmit.rs`, sending a LoRa-style chirp.

### Changed
- Replaced the opaque `Error::Sdk(String)` with a structured
  `Error::SdkApi`, so callers can react to specific failures.
- SDK warnings are logged as warnings instead of being treated as fatal,
  matching Aaronia's own drivers.

## [v0.2.4] - 2026-07-10

### Performance
- **HTTP parser:** binary formats read packet headers directly instead
  of building and discarding a JSON document for every packet. Small
  packets parse about 41% faster.
- **Float32 samples** are bulk-copied on little-endian hosts instead of
  decoded one value at a time.
- **File replay** reads a block at a time instead of one sample per
  call.
- Native SDK per-read logging moved to `trace`, off the hot path.

### Fixed
- **Native SDK unsound read path.** A zero-sample request underflowed a
  length calculation and produced an enormous slice. Packet counts and
  strides are now bounds-checked.
- **The HTTP reader task leaked.** It is now stopped when streaming
  stops and on drop, instead of holding the connection open and leaving
  the device streaming.
- **Decompression rejects zero dimensions** instead of looping forever.
- **`MmapRtsaReader::read_chunk` bounds check** no longer wraps on a
  pathological offset.
- **Default reference level corrected** from +20 dBm to -20 dBm. The old
  default desensitised the receiver.
- `HttpSource` reschedules itself after reconnecting.

### Changed
- `HttpSink` honours `timeout_ms`, which was previously ignored.

## [v0.2.3] - 2026-07-05

### Fixed
- **The HTTP source did not tune the device.** It opened the stream
  without sending a control request, so it streamed whatever the
  RTSA-Suite was already set to and ignored the requested frequency and
  span.

### Changed
- `http_iq_quickstart` takes frequency and sample rate arguments and
  logs signal power.

## [v0.2.2] - 2026-07-05

### Changed
- Dropped the explicit minimum Rust version and track stable instead, so
  a dependency raising its own floor cannot break CI.

## [v0.2.1] - 2026-07-05

### Added
- Native SDK receiver channel selection (`Rx1`, `Rx2`, `Rx1And2`).
- HTTP wire format and stream scale settings on `AaroniaConfig` and
  `AaroniaSourceBuilder`.

### Fixed
- Raised the minimum Rust version to 1.86 to fix CI builds. (v0.2.2
  dropped the fixed minimum entirely.)
- Default HTTP format changed from JSON to Float32, fixing crashes at
  high bandwidth.
- Fixed FutureSDR deadlocks in `HttpSink` by moving blocking HTTP calls
  onto a background task.

## [v0.1.1] - 2026-07-03

### Changed
- Disable `futuresdr` on docs.rs.
- Fix the licence badge.

## [v0.1.0] - 2026-07-03

### Added
- Initial release.
