# Wasm player demo

A guest module of the Cobalt Wasm IDL (`cobalt/wasm`) that fetches a packed
clear sample clip with `fetch`, loads samples into a `buffer_store`, creates a
`PUNCH_OUT` `player` paired with a `<video>` element via `setVideoSurfaceId()`,
and feeds samples with the pull model (`DecoderStatusCallback` `NEEDS_DATA` ->
one write).

## Files

| File | What it is |
| --- | --- |
| `index.html`, `main.js` | The page: one full-screen `<video>` paired via `setVideoSurfaceId(1)` and an empty `Blob` URL, plus a status/log overlay. |
| `worker.js` | Loads `player_demo.wasm`, instantiates it with `CobaltWebAssembly.instantiate()`, watches `CobaltWebAssembly.fault`, and runs the app. |
| `app/` | The guest module, in Rust: fetches the clip, manages `buffer_store`, feeds `player`, runs the seek test, frees played buffers, and verifies playback. |
| `binding/Cargo.toml` | Exposes the generated Rust guest binding (`cobalt/wasm/gen/guest`) as a Cargo package. |
| `build_app.py` | Builds `app/` into `player_demo.wasm` using the tree's Rust toolchain and checks it against `cobalt/wasm/gen/host/binding_description.json`. |
| `make_clip.py` | Synthesizes 60 s 1280x720 30 fps `testsrc2` + burned-in PTS + 440 Hz tone clips (`clip_vp9_opus.bin` and `clip_h264_aac.bin`). |
| `server.py` | Serves the demo files and generated clips on `127.0.0.1`. |

## How to build

1.  Generate the synthetic sample clips (requires `ffmpeg` on `PATH`):

    ```sh
    cobalt/demos/content/wasm-player-demo/make_clip.py
    ```

    This writes `clip_vp9_opus.bin` (VP9 + Opus with `OpusHead`) and
    `clip_h264_aac.bin` (H.264 Annex B with SPS/PPS on key frames + ADTS AAC
    with `AudioSpecificConfig`).

2.  Build `player_demo.wasm` (uses the tree's Rust toolchain, downloads
    nothing):

    ```sh
    cobalt/demos/content/wasm-player-demo/build_app.py
    ```

    `build_app.py --check` checks an existing `player_demo.wasm` against the
    IDL of the tree without rebuilding.

## How to run

1.  Build Cobalt:

    ```sh
    autoninja -C out/linux-x64x11_qa cobalt
    ```

2.  Start the demo server:

    ```sh
    cobalt/demos/content/wasm-player-demo/server.py --port 8000
    ```

    A guest module runs only on a page of `https` or `localhost` / `127.0.0.1`.

3.  Run Cobalt on Linux (pass `--use_stub_audio_sink` on a headless host
    without audio hardware):

    ```sh
    out/linux-x64x11_qa/cobalt --no-sandbox --use_stub_audio_sink \
        --remote-allow-origins=* --enable-logging=stderr --v=0 \
        --url="http://127.0.0.1:8000/index.html?form=vp9_opus&seek_after=10&seek_to=30"
    ```

    To test H.264 + AAC:

    ```sh
    out/linux-x64x11_qa/cobalt --no-sandbox --use_stub_audio_sink \
        --remote-allow-origins=* --enable-logging=stderr --v=0 \
        --url="http://127.0.0.1:8000/index.html?form=h264_aac&seek_after=10&seek_to=30"
    ```

On a device, run `server.py` on the workstation and forward the port:

```sh
adb reverse tcp:8000 tcp:8000
adb shell am start --esa commandLineArgs \
    '--url=http://127.0.0.1:8000/index.html?form=vp9_opus&seek_after=10&seek_to=30' \
    dev.cobalt.coat/dev.cobalt.app.MainActivity
```

## URL parameters

| Parameter | Default | Meaning |
| --- | --- | --- |
| `form` | `vp9_opus` | Clip form: `vp9_opus` or `h264_aac`. |
| `duration` | `0` | Playback wall-time limit in seconds (`0` plays until `END_OF_STREAM`). |
| `seek_after` | `10` | After this many seconds of media time, seek to `seek_to` (`0` disables the seek test). |
| `seek_to` | `30` | Seek target in seconds. |
| `surface_id` | `1` | Video surface ID passed to `HTMLVideoElement.setVideoSurfaceId()` and `player::create()`. |

## Pass criteria

The page sets `#status`, `document.title`, and a console line prefixed with
`wasm-player-demo:` to `PASS` when:

- `PRESENTING` is reached and `set_playback_rate(1.0)` runs.
- Media time advances at 0.95 to 1.05 of real time in steady-state playback.
- If `seek_after > 0`, the seek reaches `PRESENTING` again.
- `END_OF_STREAM` (or `duration` limit) is reached.
- No player `ErrorCallback` and no `CobaltWebAssembly.fault` occur.
