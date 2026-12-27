// Copyright 2026 The Cobalt Authors. All Rights Reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The app of the Wasm player demo: a guest module of the Cobalt Wasm IDL
//! that fetches a packed clear sample clip with `fetch`, loads samples into a
//! `buffer_store`, creates a PUNCH_OUT `player` paired to a `<video>` element
//! via `video_surface_id`, feeds samples on demand in response to
//! `DecoderStatusCallback(NEEDS_DATA)`, runs an optional seek test, frees
//! played buffers, and verifies playback progress.
//!
//! Exports called by worker.js:
//!   demo_alloc(size)  allocates a guest buffer for config text
//!   demo_run(buffer)  starts fetching and playing the clip described in buffer
//!
//! Imports provided by worker.js under namespace "demo":
//!   demo.log(text, size)  logs a line to the page and console
//!   demo.done(ok)         ends the demo with PASS (1) or FAIL (0)

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;

use cobalt_wasm::buffer_store::{
    cobalt_buffer_store_add_buffers, cobalt_buffer_store_create, cobalt_buffer_store_destroy,
    cobalt_buffer_store_get_bytes_in_use, cobalt_buffer_store_remove_buffers,
    CobaltBufferStoreBuffer, CobaltBufferStoreBufferId, COBALT_BUFFER_STORE_INVALID_BUFFER_ID,
};
use cobalt_wasm::fetch::{
    cobalt_fetch_close, cobalt_fetch_read, cobalt_fetch_start, CobaltFetchCache,
    CobaltFetchCredentials, CobaltFetchErrorCallback, CobaltFetchMethod, CobaltFetchPriority,
    CobaltFetchReadableCallback, CobaltFetchReferrerPolicy, CobaltFetchRequest,
    CobaltFetchResponseCallback, COBALT_FETCH_READ_END,
};
use cobalt_wasm::media::{
    cobalt_media_get_audio_buffer_budget, cobalt_media_get_video_buffer_budget,
    CobaltMediaAudioCodec, CobaltMediaAudioStreamInfo, CobaltMediaColorMetadata,
    CobaltMediaMasteringMetadata, CobaltMediaMatrixId, CobaltMediaPrimaryId, CobaltMediaRangeId,
    CobaltMediaTransferId, CobaltMediaType, CobaltMediaVideoCodec, CobaltMediaVideoStreamInfo,
};
use cobalt_wasm::player::{
    cobalt_player_create, cobalt_player_destroy, cobalt_player_get_info,
    cobalt_player_get_maximum_number_of_samples_per_write, cobalt_player_seek,
    cobalt_player_set_playback_rate, cobalt_player_set_volume, cobalt_player_write_audio_samples,
    cobalt_player_write_end_of_stream, cobalt_player_write_video_samples, CobaltPlayerAudioSample,
    CobaltPlayerDecoderState, CobaltPlayerDecoderStatusCallback, CobaltPlayerError,
    CobaltPlayerErrorCallback, CobaltPlayerInfo, CobaltPlayerOutputMode, CobaltPlayerState,
    CobaltPlayerStatusCallback, CobaltPlayerVideoSample, CobaltPlayerWriteResult,
};
use cobalt_wasm::runtime::{
    CobaltRuntimeErrorMessage, CobaltRuntimeHandle, COBALT_RUNTIME_INVALID_HANDLE,
};
use cobalt_wasm::system::{
    cobalt_system_cancel_timer, cobalt_system_monotonic_time, cobalt_system_set_timer,
    CobaltSystemTimerCallback,
};

#[link(wasm_import_module = "demo")]
extern "C" {
    #[link_name = "log"]
    fn demo_log(text: *const u8, size: usize);
    #[link_name = "done"]
    fn demo_done(ok: u32);
}

fn log(text: &str) {
    // SAFETY: the page reads `size` bytes at `text`, which are valid UTF-8 for
    // the duration of the call.
    unsafe { demo_log(text.as_ptr(), text.len()) }
}

fn done(ok: bool) {
    // SAFETY: the import takes an integer flag.
    unsafe { demo_done(ok as u32) }
}

const CLIP_MAGIC: &[u8; 8] = b"CWPD0001";
const FETCH_READ_CHUNK: usize = 65536;
const BUFFER_STORE_MAX_BYTES: i32 = 16 * 1024 * 1024;
const PRELOAD_BATCH_SAMPLES: usize = 64;
const FREE_BEHIND_MARGIN_US: i64 = 1_000_000;
const MIN_RATE_SEGMENT_US: i64 = 2_000_000;
const MIN_PLAYBACK_RATE_RATIO: f64 = 0.95;
const MAX_PLAYBACK_RATE_RATIO: f64 = 1.05;

struct Config {
    video_surface_id: u32,
    duration_limit_ms: i64,
    seek_after_ms: i64,
    seek_to_ms: i64,
}

struct FetchState {
    handle: CobaltRuntimeHandle,
    status: Option<i32>,
    body: Vec<u8>,
    finished: bool,
}

struct ActiveFetch {
    state: Rc<RefCell<FetchState>>,
    _response_cb: CobaltFetchResponseCallback,
    _readable_cb: CobaltFetchReadableCallback,
    _error_cb: CobaltFetchErrorCallback,
}

struct SampleMeta {
    offset: usize,
    size: usize,
    timestamp_us: i64,
    discard_front_us: i64,
    is_key_frame: bool,
    buffer_id: CobaltBufferStoreBufferId,
}

struct Clip {
    raw: Vec<u8>,
    duration_us: i64,
    audio_codec: CobaltMediaAudioCodec,
    audio_channels: u32,
    audio_sample_rate: u32,
    audio_bits_per_sample: u32,
    audio_mime: String,
    audio_config: Vec<u8>,
    video_codec: CobaltMediaVideoCodec,
    video_width: i32,
    video_height: i32,
    video_mime: String,
    audio_samples: Vec<SampleMeta>,
    video_samples: Vec<SampleMeta>,
}

struct RateCheck {
    label: &'static str,
    ratio: f64,
    delta_media_us: i64,
    delta_wall_us: i64,
}

struct PlayerSession {
    config: Config,
    clip: Clip,
    store: CobaltRuntimeHandle,
    player: CobaltRuntimeHandle,
    timer: CobaltRuntimeHandle,
    max_audio_per_write: usize,
    max_video_per_write: usize,
    audio_cursor: usize,
    video_cursor: usize,
    audio_writes: u32,
    video_writes: u32,
    audio_eos_written: bool,
    video_eos_written: bool,
    buffers_added: usize,
    buffers_freed: usize,
    initial_seek_sent: bool,
    initial_presenting_reached: bool,
    seek_triggered: bool,
    waiting_for_seek_presenting: bool,
    seek_presenting_reached: bool,
    in_presenting: bool,
    segment_label: &'static str,
    segment_start: Option<(i64, i64)>,
    segment_last: Option<(i64, i64)>,
    rate_checks: Vec<RateCheck>,
    presenting_started_at_us: Option<i64>,
    accumulated_presenting_us: i64,
    had_error: bool,
    finished: bool,
    _decoder_cb: CobaltPlayerDecoderStatusCallback,
    _status_cb: CobaltPlayerStatusCallback,
    _error_cb: CobaltPlayerErrorCallback,
    _timer_cb: Option<CobaltSystemTimerCallback>,
}

thread_local! {
    static BUFFERS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    static PENDING_CONFIG: RefCell<Option<Config>> = const { RefCell::new(None) };
    static ACTIVE_FETCH: RefCell<Option<ActiveFetch>> = const { RefCell::new(None) };
    static SESSION: RefCell<Option<PlayerSession>> = const { RefCell::new(None) };
}

fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            log(&format!("the app panicked: {info}"));
            done(false);
        }));
    });
}

fn monotonic_us() -> i64 {
    let mut now = 0i64;
    cobalt_system_monotonic_time(&mut now);
    now
}

fn empty_player_info() -> CobaltPlayerInfo {
    CobaltPlayerInfo {
        current_media_timestamp: 0,
        duration: 0,
        start_date: 0,
        frame_width: 0,
        frame_height: 0,
        is_paused: false,
        volume: 0.0,
        total_video_frames: 0,
        dropped_video_frames: 0,
        corrupted_video_frames: 0,
        playback_rate: 0.0,
    }
}

fn bt709_sdr_color_metadata() -> CobaltMediaColorMetadata {
    CobaltMediaColorMetadata {
        bits_per_channel: 8,
        chroma_subsampling_horizontal: 1,
        chroma_subsampling_vertical: 1,
        cb_subsampling_horizontal: 0,
        cb_subsampling_vertical: 0,
        chroma_siting_horizontal: 0,
        chroma_siting_vertical: 0,
        mastering_metadata: CobaltMediaMasteringMetadata {
            primary_r_chromaticity_x: 0.0,
            primary_r_chromaticity_y: 0.0,
            primary_g_chromaticity_x: 0.0,
            primary_g_chromaticity_y: 0.0,
            primary_b_chromaticity_x: 0.0,
            primary_b_chromaticity_y: 0.0,
            white_point_chromaticity_x: 0.0,
            white_point_chromaticity_y: 0.0,
            luminance_max: 0.0,
            luminance_min: 0.0,
        },
        max_cll: 0,
        max_fall: 0,
        primaries: CobaltMediaPrimaryId::BT709,
        transfer: CobaltMediaTransferId::BT709,
        matrix: CobaltMediaMatrixId::BT709,
        range: CobaltMediaRangeId::LIMITED,
        custom_primary_matrix: [0.0; 12],
    }
}

fn error_message_str(buf: &CobaltRuntimeErrorMessage) -> &str {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).unwrap_or("<non-utf8 error message>")
}

fn state_name(state: CobaltPlayerState) -> &'static str {
    match state {
        CobaltPlayerState::INITIALIZED => "INITIALIZED",
        CobaltPlayerState::PREROLLING => "PREROLLING",
        CobaltPlayerState::PRESENTING => "PRESENTING",
        CobaltPlayerState::END_OF_STREAM => "END_OF_STREAM",
        CobaltPlayerState::DESTROYED => "DESTROYED",
        _ => "UNKNOWN",
    }
}

fn error_name(err: CobaltPlayerError) -> &'static str {
    match err {
        CobaltPlayerError::DECODE => "DECODE",
        CobaltPlayerError::CAPABILITY_CHANGED => "CAPABILITY_CHANGED",
        _ => "UNKNOWN",
    }
}

fn write_result_name(res: CobaltPlayerWriteResult) -> &'static str {
    match res {
        CobaltPlayerWriteResult::PLAYER_ERROR => "PLAYER_ERROR",
        CobaltPlayerWriteResult::WRITTEN => "WRITTEN",
        CobaltPlayerWriteResult::NOT_READY => "NOT_READY",
        CobaltPlayerWriteResult::INVALID_SAMPLE_COUNT => "INVALID_SAMPLE_COUNT",
        CobaltPlayerWriteResult::INVALID_SAMPLE => "INVALID_SAMPLE",
        CobaltPlayerWriteResult::NO_STREAM => "NO_STREAM",
        CobaltPlayerWriteResult::END_OF_STREAM_WRITTEN => "END_OF_STREAM_WRITTEN",
        _ => "UNKNOWN",
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or_else(|| "integer overflow".to_string())?;
        if end > self.data.len() {
            return Err(format!("truncated clip at offset {} (need {n} bytes)", self.pos));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn utf8(&mut self, len: usize) -> Result<String, String> {
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|e| format!("invalid UTF-8 in clip header: {e}"))
    }
}

fn parse_clip(raw: Vec<u8>) -> Result<Clip, String> {
    let (
        duration_us,
        audio_codec,
        audio_channels,
        audio_sample_rate,
        audio_bits_per_sample,
        audio_mime,
        audio_config,
        video_codec,
        video_width,
        video_height,
        video_mime,
        audio_samples,
        video_samples,
    ) = {
        let mut r = Reader::new(&raw);
        let magic = r.take(8)?;
        if magic != CLIP_MAGIC {
            return Err(format!("unexpected clip magic: {magic:?}"));
        }
        let duration_us = r.i64()?;
        let audio_codec = CobaltMediaAudioCodec(r.u32()?);
        let audio_channels = r.u32()?;
        let audio_sample_rate = r.u32()?;
        let audio_bits_per_sample = r.u32()?;
        let audio_mime_len = r.u16()? as usize;
        let audio_mime = r.utf8(audio_mime_len)?;
        let audio_config_len = r.u16()? as usize;
        let audio_config = r.take(audio_config_len)?.to_vec();
        let video_codec = CobaltMediaVideoCodec(r.u32()?);
        let video_width = r.i32()?;
        let video_height = r.i32()?;
        let video_mime_len = r.u16()? as usize;
        let video_mime = r.utf8(video_mime_len)?;
        let sample_count = r.u32()? as usize;

        let mut audio_samples = Vec::new();
        let mut video_samples = Vec::new();
        for _ in 0..sample_count {
            let media_type = r.u8()?;
            let flags = r.u8()?;
            let timestamp_us = r.i64()?;
            let discard_front_us = r.i64()?;
            let size = r.u32()? as usize;
            let offset = r.pos;
            let _ = r.take(size)?;
            if size == 0 {
                continue;
            }
            let meta = SampleMeta {
                offset,
                size,
                timestamp_us,
                discard_front_us,
                is_key_frame: (flags & 1) != 0,
                buffer_id: COBALT_BUFFER_STORE_INVALID_BUFFER_ID,
            };
            match media_type {
                0 => audio_samples.push(meta),
                1 => video_samples.push(meta),
                other => return Err(format!("unknown sample media_type: {other}")),
            }
        }
        (
            duration_us,
            audio_codec,
            audio_channels,
            audio_sample_rate,
            audio_bits_per_sample,
            audio_mime,
            audio_config,
            video_codec,
            video_width,
            video_height,
            video_mime,
            audio_samples,
            video_samples,
        )
    };

    Ok(Clip {
        raw,
        duration_us,
        audio_codec,
        audio_channels,
        audio_sample_rate,
        audio_bits_per_sample,
        audio_mime,
        audio_config,
        video_codec,
        video_width,
        video_height,
        video_mime,
        audio_samples,
        video_samples,
    })
}

fn start_fetch(clip_url: &str) -> bool {
    log(&format!("fetch: starting GET {clip_url}"));
    let state = Rc::new(RefCell::new(FetchState {
        handle: COBALT_RUNTIME_INVALID_HANDLE,
        status: None,
        body: Vec::new(),
        finished: false,
    }));

    let response_cb = {
        let state = state.clone();
        CobaltFetchResponseCallback::new(move |status, _headers| {
            state.borrow_mut().status = Some(status);
            log(&format!("fetch: response status {status}"));
        })
    };
    let readable_cb = {
        let state = state.clone();
        CobaltFetchReadableCallback::new(move || on_fetch_readable(&state))
    };
    let error_cb = {
        let state = state.clone();
        CobaltFetchErrorCallback::new(move |error| {
            {
                let mut st = state.borrow_mut();
                if st.finished {
                    return;
                }
                st.finished = true;
            }
            log(&format!("fetch: network error {error}"));
            close_active_fetch();
            done(false);
        })
    };

    let request = CobaltFetchRequest {
        url: clip_url,
        method: CobaltFetchMethod::GET,
        headers: &[],
        body: &[],
        credentials: CobaltFetchCredentials::SAME_ORIGIN,
        cache: CobaltFetchCache::NO_STORE,
        priority: CobaltFetchPriority::HIGH,
        referrer_policy: CobaltFetchReferrerPolicy::DEFAULT,
    };
    let handle = cobalt_fetch_start(&request, &response_cb, &readable_cb, &error_cb);
    if handle == COBALT_RUNTIME_INVALID_HANDLE {
        log("fetch: cobalt_fetch_start returned 0");
        return false;
    }
    state.borrow_mut().handle = handle;
    ACTIVE_FETCH.with(|slot| {
        *slot.borrow_mut() = Some(ActiveFetch {
            state,
            _response_cb: response_cb,
            _readable_cb: readable_cb,
            _error_cb: error_cb,
        });
    });
    true
}

fn close_active_fetch() -> Option<(Option<i32>, Vec<u8>)> {
    let active = ACTIVE_FETCH.with(|slot| slot.borrow_mut().take())?;
    let result = {
        let mut st = active.state.borrow_mut();
        if st.handle != COBALT_RUNTIME_INVALID_HANDLE {
            cobalt_fetch_close(st.handle);
            st.handle = COBALT_RUNTIME_INVALID_HANDLE;
        }
        (st.status, std::mem::take(&mut st.body))
    };
    drop(active);
    Some(result)
}

fn on_fetch_readable(state: &Rc<RefCell<FetchState>>) {
    let mut completed = false;
    let mut read_err = false;
    {
        let mut st = state.borrow_mut();
        if st.finished {
            return;
        }
        let handle = st.handle;
        let mut buf = vec![0u8; FETCH_READ_CHUNK];
        loop {
            let n = cobalt_fetch_read(handle, &mut buf);
            if n > 0 {
                st.body.extend_from_slice(&buf[..n as usize]);
            } else if n == 0 {
                break;
            } else if n == COBALT_FETCH_READ_END {
                st.finished = true;
                completed = true;
                break;
            } else {
                // READ_ERROR: ErrorCallback will also run; handle cleanly here.
                read_err = true;
                break;
            }
        }
    }
    if read_err {
        log("fetch: read() returned READ_ERROR");
        return;
    }
    if completed {
        let Some((status, body)) = close_active_fetch() else {
            return;
        };
        if status != Some(200) {
            log(&format!("fetch: unexpected HTTP status {status:?}"));
            done(false);
            return;
        }
        log(&format!("fetch: received {} bytes", body.len()));
        let Some(config) = PENDING_CONFIG.with(|slot| slot.borrow_mut().take()) else {
            log("internal error: missing pending config");
            done(false);
            return;
        };
        start_playback(config, body);
    }
}

fn preload_samples(
    store: CobaltRuntimeHandle,
    raw: &[u8],
    samples: &mut [SampleMeta],
    start: usize,
    count: usize,
) -> usize {
    let end = start.saturating_add(count).min(samples.len());
    let mut indices = Vec::new();
    let mut bufs = Vec::new();
    for (idx, s) in samples.iter().enumerate().take(end).skip(start) {
        if s.buffer_id == COBALT_BUFFER_STORE_INVALID_BUFFER_ID {
            indices.push(idx);
            bufs.push(CobaltBufferStoreBuffer { data: &raw[s.offset..s.offset + s.size] });
        }
    }
    if bufs.is_empty() {
        return 0;
    }
    let mut ids = vec![COBALT_BUFFER_STORE_INVALID_BUFFER_ID; bufs.len()];
    let added = cobalt_buffer_store_add_buffers(store, &bufs, &mut ids) as usize;
    for i in 0..added {
        samples[indices[i]].buffer_id = ids[i];
    }
    added
}

fn free_played_buffers(session: &mut PlayerSession, cutoff_us: i64, free_all_before_cursor: bool) {
    let mut to_free = Vec::new();
    for s in session.clip.audio_samples.iter_mut().take(session.audio_cursor) {
        if s.buffer_id != COBALT_BUFFER_STORE_INVALID_BUFFER_ID
            && (free_all_before_cursor || s.timestamp_us + FREE_BEHIND_MARGIN_US < cutoff_us)
        {
            to_free.push(s.buffer_id);
            s.buffer_id = COBALT_BUFFER_STORE_INVALID_BUFFER_ID;
        }
    }
    for s in session.clip.video_samples.iter_mut().take(session.video_cursor) {
        if s.buffer_id != COBALT_BUFFER_STORE_INVALID_BUFFER_ID
            && (free_all_before_cursor || s.timestamp_us + FREE_BEHIND_MARGIN_US < cutoff_us)
        {
            to_free.push(s.buffer_id);
            s.buffer_id = COBALT_BUFFER_STORE_INVALID_BUFFER_ID;
        }
    }
    if !to_free.is_empty() {
        cobalt_buffer_store_remove_buffers(session.store, &to_free);
        session.buffers_freed += to_free.len();
    }
}

fn close_rate_segment(session: &mut PlayerSession) {
    if let (Some((t0, m0)), Some((t1, m1))) = (session.segment_start.take(), session.segment_last.take()) {
        let dt = t1 - t0;
        let dm = m1 - m0;
        if dt >= MIN_RATE_SEGMENT_US {
            let ratio = (dm as f64) / (dt as f64);
            session.rate_checks.push(RateCheck {
                label: session.segment_label,
                ratio,
                delta_media_us: dm,
                delta_wall_us: dt,
            });
        }
    }
    if let Some(start_us) = session.presenting_started_at_us.take() {
        session.accumulated_presenting_us += (monotonic_us() - start_us).max(0);
    }
    session.in_presenting = false;
}

fn total_presenting_us(session: &PlayerSession, now_us: i64) -> i64 {
    let current = session
        .presenting_started_at_us
        .map_or(0, |start| (now_us - start).max(0));
    session.accumulated_presenting_us + current
}

fn start_playback(config: Config, raw: Vec<u8>) {
    let clip = match parse_clip(raw) {
        Ok(clip) => clip,
        Err(err) => {
            log(&format!("clip parse error: {err}"));
            done(false);
            return;
        }
    };
    log(&format!(
        "clip: duration={:.3}s audio_codec={} ({}ch {}Hz config={}B samples={}) \
         video_codec={} ({}x{} samples={})",
        clip.duration_us as f64 / 1_000_000.0,
        clip.audio_codec.0,
        clip.audio_channels,
        clip.audio_sample_rate,
        clip.audio_config.len(),
        clip.audio_samples.len(),
        clip.video_codec.0,
        clip.video_width,
        clip.video_height,
        clip.video_samples.len(),
    ));

    let audio_budget = cobalt_media_get_audio_buffer_budget();
    let video_budget =
        cobalt_media_get_video_buffer_budget(clip.video_codec, clip.video_width, clip.video_height, 8);
    log(&format!("media: audio_budget={audio_budget} video_budget={video_budget}"));

    let store = cobalt_buffer_store_create(BUFFER_STORE_MAX_BYTES);
    if store == COBALT_RUNTIME_INVALID_HANDLE {
        log("buffer_store::create failed");
        done(false);
        return;
    }

    let decoder_cb = CobaltPlayerDecoderStatusCallback::new(|player, media_type, state| {
        on_decoder_status(player, media_type, state);
    });
    let status_cb = CobaltPlayerStatusCallback::new(|player, state| {
        on_player_status(player, state);
    });
    let error_cb = CobaltPlayerErrorCallback::new(|player, error, message| {
        on_player_error(player, error, message);
    });

    let audio_info = CobaltMediaAudioStreamInfo {
        codec: clip.audio_codec,
        mime: &clip.audio_mime,
        number_of_channels: clip.audio_channels,
        samples_per_second: clip.audio_sample_rate,
        bits_per_sample: clip.audio_bits_per_sample,
        audio_specific_config: &clip.audio_config,
    };
    let video_info = CobaltMediaVideoStreamInfo {
        codec: clip.video_codec,
        mime: &clip.video_mime,
        max_video_capabilities: "",
        frame_width: clip.video_width,
        frame_height: clip.video_height,
        color_metadata: bt709_sdr_color_metadata(),
    };
    let mut err_buf: CobaltRuntimeErrorMessage = [0u8; 256];
    let player = cobalt_player_create(
        store,
        COBALT_RUNTIME_INVALID_HANDLE,
        config.video_surface_id,
        &audio_info,
        &video_info,
        CobaltPlayerOutputMode::PUNCH_OUT,
        &[],
        &decoder_cb,
        &status_cb,
        &error_cb,
        &mut err_buf,
    );
    if player == COBALT_RUNTIME_INVALID_HANDLE {
        log(&format!("player::create failed: {}", error_message_str(&err_buf)));
        cobalt_buffer_store_destroy(store);
        done(false);
        return;
    }

    let max_audio = cobalt_player_get_maximum_number_of_samples_per_write(
        player,
        CobaltMediaType::AUDIO,
    )
    .max(1) as usize;
    let max_video = cobalt_player_get_maximum_number_of_samples_per_write(
        player,
        CobaltMediaType::VIDEO,
    )
    .max(1) as usize;
    log(&format!(
        "player: created handle={player} surface_id={} max_samples_per_write=(audio={max_audio}, video={max_video})",
        config.video_surface_id
    ));
    cobalt_player_set_volume(player, 1.0);

    let mut session = PlayerSession {
        config,
        clip,
        store,
        player,
        timer: COBALT_RUNTIME_INVALID_HANDLE,
        max_audio_per_write: max_audio,
        max_video_per_write: max_video,
        audio_cursor: 0,
        video_cursor: 0,
        audio_writes: 0,
        video_writes: 0,
        audio_eos_written: false,
        video_eos_written: false,
        buffers_added: 0,
        buffers_freed: 0,
        initial_seek_sent: false,
        initial_presenting_reached: false,
        seek_triggered: false,
        waiting_for_seek_presenting: false,
        seek_presenting_reached: false,
        in_presenting: false,
        segment_label: "initial",
        segment_start: None,
        segment_last: None,
        rate_checks: Vec::new(),
        presenting_started_at_us: None,
        accumulated_presenting_us: 0,
        had_error: false,
        finished: false,
        _decoder_cb: decoder_cb,
        _status_cb: status_cb,
        _error_cb: error_cb,
        _timer_cb: None,
    };

    // Preload initial batch of samples into the host buffer store.
    let added_a = preload_samples(
        session.store,
        &session.clip.raw,
        &mut session.clip.audio_samples,
        0,
        PRELOAD_BATCH_SAMPLES,
    );
    let added_v = preload_samples(
        session.store,
        &session.clip.raw,
        &mut session.clip.video_samples,
        0,
        PRELOAD_BATCH_SAMPLES,
    );
    session.buffers_added += added_a + added_v;
    log(&format!(
        "buffer_store: preloaded audio={added_a} video={added_v} bytes_in_use={}",
        cobalt_buffer_store_get_bytes_in_use(session.store)
    ));

    let timer_cb = CobaltSystemTimerCallback::new(on_poll_timer);
    let timer = cobalt_system_set_timer(1000, true, &timer_cb);
    session.timer = timer;
    session._timer_cb = Some(timer_cb);

    SESSION.with(|slot| *slot.borrow_mut() = Some(session));
}

fn on_decoder_status(
    player_handle: CobaltRuntimeHandle,
    media_type: CobaltMediaType,
    state: CobaltPlayerDecoderState,
) {
    if state != CobaltPlayerDecoderState::NEEDS_DATA {
        log(&format!("decoder_status: unexpected state {}", state.0));
        return;
    }
    let mut fatal_error: Option<String> = None;
    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.finished || session.player != player_handle {
            return;
        }
        match media_type {
            CobaltMediaType::AUDIO => {
                if session.audio_cursor >= session.clip.audio_samples.len() {
                    if !session.audio_eos_written {
                        let res = cobalt_player_write_end_of_stream(
                            session.player,
                            CobaltMediaType::AUDIO,
                        );
                        if res == CobaltPlayerWriteResult::WRITTEN {
                            session.audio_eos_written = true;
                            log("audio: wrote END_OF_STREAM");
                        } else {
                            log(&format!(
                                "write_end_of_stream(AUDIO) returned {} ({})",
                                write_result_name(res),
                                res.0
                            ));
                        }
                    }
                    return;
                }
                let want = session
                    .max_audio_per_write
                    .min(session.clip.audio_samples.len() - session.audio_cursor);
                if session.clip.audio_samples[session.audio_cursor].buffer_id
                    == COBALT_BUFFER_STORE_INVALID_BUFFER_ID
                {
                    let added = preload_samples(
                        session.store,
                        &session.clip.raw,
                        &mut session.clip.audio_samples,
                        session.audio_cursor,
                        want.max(PRELOAD_BATCH_SAMPLES),
                    );
                    session.buffers_added += added;
                    if added == 0 {
                        let mut info = empty_player_info();
                        cobalt_player_get_info(session.player, &mut info);
                        free_played_buffers(session, info.current_media_timestamp, false);
                        let retry = preload_samples(
                            session.store,
                            &session.clip.raw,
                            &mut session.clip.audio_samples,
                            session.audio_cursor,
                            want.max(PRELOAD_BATCH_SAMPLES),
                        );
                        session.buffers_added += retry;
                        if retry == 0 {
                            fatal_error = Some(format!(
                                "buffer_store full: could not add audio sample {} (bytes_in_use={})",
                                session.audio_cursor,
                                cobalt_buffer_store_get_bytes_in_use(session.store)
                            ));
                            return;
                        }
                    }
                }
                let mut batch = Vec::with_capacity(want);
                for s in &session.clip.audio_samples[session.audio_cursor..session.audio_cursor + want]
                {
                    if s.buffer_id == COBALT_BUFFER_STORE_INVALID_BUFFER_ID {
                        break;
                    }
                    batch.push(CobaltPlayerAudioSample {
                        buffer: s.buffer_id,
                        timestamp: s.timestamp_us,
                        discarded_duration_from_front: s.discard_front_us,
                        discarded_duration_from_back: 0,
                        drm_info: None,
                    });
                }
                let res = cobalt_player_write_audio_samples(session.player, &batch);
                if res == CobaltPlayerWriteResult::WRITTEN {
                    session.audio_cursor += batch.len();
                    session.audio_writes += 1;
                } else {
                    log(&format!(
                        "write_audio_samples returned {} ({})",
                        write_result_name(res),
                        res.0
                    ));
                }
            }
            CobaltMediaType::VIDEO => {
                if session.video_cursor >= session.clip.video_samples.len() {
                    if !session.video_eos_written {
                        let res = cobalt_player_write_end_of_stream(
                            session.player,
                            CobaltMediaType::VIDEO,
                        );
                        if res == CobaltPlayerWriteResult::WRITTEN {
                            session.video_eos_written = true;
                            log("video: wrote END_OF_STREAM");
                        } else {
                            log(&format!(
                                "write_end_of_stream(VIDEO) returned {} ({})",
                                write_result_name(res),
                                res.0
                            ));
                        }
                    }
                    return;
                }
                let want = session
                    .max_video_per_write
                    .min(session.clip.video_samples.len() - session.video_cursor);
                if session.clip.video_samples[session.video_cursor].buffer_id
                    == COBALT_BUFFER_STORE_INVALID_BUFFER_ID
                {
                    let added = preload_samples(
                        session.store,
                        &session.clip.raw,
                        &mut session.clip.video_samples,
                        session.video_cursor,
                        want.max(PRELOAD_BATCH_SAMPLES),
                    );
                    session.buffers_added += added;
                    if added == 0 {
                        let mut info = empty_player_info();
                        cobalt_player_get_info(session.player, &mut info);
                        free_played_buffers(session, info.current_media_timestamp, false);
                        let retry = preload_samples(
                            session.store,
                            &session.clip.raw,
                            &mut session.clip.video_samples,
                            session.video_cursor,
                            want.max(PRELOAD_BATCH_SAMPLES),
                        );
                        session.buffers_added += retry;
                        if retry == 0 {
                            fatal_error = Some(format!(
                                "buffer_store full: could not add video sample {} (bytes_in_use={})",
                                session.video_cursor,
                                cobalt_buffer_store_get_bytes_in_use(session.store)
                            ));
                            return;
                        }
                    }
                }
                let mut batch = Vec::with_capacity(want);
                for s in &session.clip.video_samples[session.video_cursor..session.video_cursor + want]
                {
                    if s.buffer_id == COBALT_BUFFER_STORE_INVALID_BUFFER_ID {
                        break;
                    }
                    batch.push(CobaltPlayerVideoSample {
                        buffer: s.buffer_id,
                        timestamp: s.timestamp_us,
                        is_key_frame: s.is_key_frame,
                        side_data: None,
                        drm_info: None,
                    });
                }
                let res = cobalt_player_write_video_samples(session.player, &batch);
                if res == CobaltPlayerWriteResult::WRITTEN {
                    session.video_cursor += batch.len();
                    session.video_writes += 1;
                } else {
                    log(&format!(
                        "write_video_samples returned {} ({})",
                        write_result_name(res),
                        res.0
                    ));
                }
            }
            other => {
                log(&format!("decoder_status: unknown media_type {}", other.0));
            }
        }
    });
    if let Some(err) = fatal_error {
        log(&format!("fatal: {err}"));
        finish_session(false, "buffer_store_full");
    }
}

fn on_player_status(player_handle: CobaltRuntimeHandle, state: CobaltPlayerState) {
    let mut should_finish_eos = false;
    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.finished || session.player != player_handle {
            return;
        }
        log(&format!("state: {} ({})", state_name(state), state.0));
        match state {
            CobaltPlayerState::INITIALIZED => {
                if !session.initial_seek_sent {
                    session.initial_seek_sent = true;
                    log("seek: initial seek(0)");
                    cobalt_player_seek(session.player, 0);
                }
            }
            CobaltPlayerState::PRESENTING => {
                if !cobalt_player_set_playback_rate(session.player, 1.0) {
                    log("player::set_playback_rate(1.0) returned false");
                }
                if !session.initial_presenting_reached {
                    session.initial_presenting_reached = true;
                }
                if session.waiting_for_seek_presenting {
                    session.waiting_for_seek_presenting = false;
                    session.seek_presenting_reached = true;
                    session.segment_label = "post_seek";
                } else {
                    session.segment_label = "pre_seek";
                }
                session.in_presenting = true;
                session.segment_start = None;
                session.segment_last = None;
                session.presenting_started_at_us = Some(monotonic_us());
            }
            CobaltPlayerState::END_OF_STREAM => {
                close_rate_segment(session);
                should_finish_eos = true;
            }
            _ => {}
        }
    });
    if should_finish_eos {
        finish_session(true, "END_OF_STREAM");
    }
}

fn on_player_error(
    player_handle: CobaltRuntimeHandle,
    error: CobaltPlayerError,
    message: &str,
) {
    let mut matched = false;
    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.finished || session.player != player_handle {
            return;
        }
        session.had_error = true;
        matched = true;
        log(&format!("error: {} ({}): {message}", error_name(error), error.0));
    });
    if matched {
        finish_session(false, "player_error");
    }
}

fn find_video_keyframe_at_or_before(samples: &[SampleMeta], target_us: i64) -> usize {
    let mut chosen = 0;
    for (i, s) in samples.iter().enumerate() {
        if s.timestamp_us > target_us {
            break;
        }
        if s.is_key_frame {
            chosen = i;
        }
    }
    chosen
}

fn find_audio_at_or_before(samples: &[SampleMeta], target_us: i64) -> usize {
    let mut chosen = 0;
    for (i, s) in samples.iter().enumerate() {
        if s.timestamp_us > target_us {
            break;
        }
        chosen = i;
    }
    chosen
}

fn on_poll_timer() {
    let mut should_finish_duration = false;
    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.finished {
            return;
        }
        let now_us = monotonic_us();
        let mut info = empty_player_info();
        cobalt_player_get_info(session.player, &mut info);

        free_played_buffers(session, info.current_media_timestamp, false);

        if session.in_presenting {
            if session.segment_start.is_none() {
                session.segment_start = Some((now_us, info.current_media_timestamp));
            }
            session.segment_last = Some((now_us, info.current_media_timestamp));
        }

        let store_bytes = cobalt_buffer_store_get_bytes_in_use(session.store);
        log(&format!(
            "info: media_time={:.3}s frames={} dropped={} corrupted={} size={}x{} rate={:.2} paused={} writes=({},{}) store_bytes={} freed={}",
            info.current_media_timestamp as f64 / 1_000_000.0,
            info.total_video_frames,
            info.dropped_video_frames,
            info.corrupted_video_frames,
            info.frame_width,
            info.frame_height,
            info.playback_rate,
            info.is_paused,
            session.audio_writes,
            session.video_writes,
            store_bytes,
            session.buffers_freed,
        ));

        // Optional seek test: after `seek_after_ms` of playback, seek to `seek_to_ms`.
        if session.config.seek_after_ms > 0
            && !session.seek_triggered
            && session.in_presenting
            && info.current_media_timestamp >= session.config.seek_after_ms * 1000
        {
            close_rate_segment(session);
            let seek_to_us = session.config.seek_to_ms * 1000;
            let video_idx =
                find_video_keyframe_at_or_before(&session.clip.video_samples, seek_to_us);
            let video_ts = session
                .clip
                .video_samples
                .get(video_idx)
                .map_or(seek_to_us, |s| s.timestamp_us);
            let audio_idx = find_audio_at_or_before(&session.clip.audio_samples, video_ts);
            let audio_ts = session
                .clip
                .audio_samples
                .get(audio_idx)
                .map_or(seek_to_us, |s| s.timestamp_us);

            session.video_cursor = video_idx;
            session.audio_cursor = audio_idx;
            session.audio_eos_written = false;
            session.video_eos_written = false;
            session.seek_triggered = true;
            session.waiting_for_seek_presenting = true;

            free_played_buffers(session, seek_to_us, true);
            let added_a = preload_samples(
                session.store,
                &session.clip.raw,
                &mut session.clip.audio_samples,
                audio_idx,
                PRELOAD_BATCH_SAMPLES,
            );
            let added_v = preload_samples(
                session.store,
                &session.clip.raw,
                &mut session.clip.video_samples,
                video_idx,
                PRELOAD_BATCH_SAMPLES,
            );
            session.buffers_added += added_a + added_v;

            log(&format!(
                "seek: seeking to {:.3}s (video_idx={} video_ts={:.3}s audio_idx={} audio_ts={:.3}s)",
                seek_to_us as f64 / 1_000_000.0,
                video_idx,
                video_ts as f64 / 1_000_000.0,
                audio_idx,
                audio_ts as f64 / 1_000_000.0,
            ));
            cobalt_player_seek(session.player, seek_to_us);
            return;
        }

        // Optional duration limit (wall presenting time).
        if session.config.duration_limit_ms > 0
            && session.in_presenting
            && total_presenting_us(session, now_us) >= session.config.duration_limit_ms * 1000
        {
            close_rate_segment(session);
            should_finish_duration = true;
        }
    });
    if should_finish_duration {
        finish_session(true, "duration_limit");
    }
}

fn finish_session(end_reached: bool, reason: &str) {
    let Some(mut session) = SESSION.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    session.finished = true;
    close_rate_segment(&mut session);

    let mut info = empty_player_info();
    if session.player != COBALT_RUNTIME_INVALID_HANDLE && !session.had_error {
        cobalt_player_get_info(session.player, &mut info);
    }

    if session.timer != COBALT_RUNTIME_INVALID_HANDLE {
        cobalt_system_cancel_timer(session.timer);
        session.timer = COBALT_RUNTIME_INVALID_HANDLE;
    }
    if session.player != COBALT_RUNTIME_INVALID_HANDLE {
        cobalt_player_destroy(session.player);
        session.player = COBALT_RUNTIME_INVALID_HANDLE;
    }
    if session.store != COBALT_RUNTIME_INVALID_HANDLE {
        cobalt_buffer_store_destroy(session.store);
        session.store = COBALT_RUNTIME_INVALID_HANDLE;
    }

    let mut failures = Vec::new();
    if session.had_error {
        failures.push("player error callback fired".to_string());
    }
    if !session.initial_presenting_reached {
        failures.push("initial PRESENTING not reached".to_string());
    }
    if session.config.seek_after_ms > 0 {
        if !session.seek_triggered {
            failures.push("seek was not triggered".to_string());
        } else if !session.seek_presenting_reached {
            failures.push("post-seek PRESENTING not reached".to_string());
        }
    }
    if !end_reached {
        failures.push(format!("stopped early ({reason})"));
    }
    if session.rate_checks.is_empty() {
        failures.push("no steady-state playback rate measurement".to_string());
    } else {
        for check in &session.rate_checks {
            log(&format!(
                "rate_check({}): ratio={:.4} (delta_media={:.3}s delta_wall={:.3}s)",
                check.label,
                check.ratio,
                check.delta_media_us as f64 / 1_000_000.0,
                check.delta_wall_us as f64 / 1_000_000.0,
            ));
            if !(MIN_PLAYBACK_RATE_RATIO..=MAX_PLAYBACK_RATE_RATIO).contains(&check.ratio) {
                failures.push(format!(
                    "rate_check({}) {:.4} outside [{:.2}, {:.2}]",
                    check.label, check.ratio, MIN_PLAYBACK_RATE_RATIO, MAX_PLAYBACK_RATE_RATIO
                ));
            }
        }
    }

    log(&format!(
        "summary: reason={reason} final_media_time={:.3}s frames={} dropped={} corrupted={} \
         size={}x{} writes=({},{}) buffers=(added={}, freed={})",
        info.current_media_timestamp as f64 / 1_000_000.0,
        info.total_video_frames,
        info.dropped_video_frames,
        info.corrupted_video_frames,
        info.frame_width,
        info.frame_height,
        session.audio_writes,
        session.video_writes,
        session.buffers_added,
        session.buffers_freed,
    ));
    for f in &failures {
        log(&format!("FAIL_REASON: {f}"));
    }

    let ok = failures.is_empty();
    drop(session);
    done(ok);
}

#[no_mangle]
pub extern "C" fn demo_alloc(size: usize) -> *mut u8 {
    init();
    let mut buffer = Vec::new();
    if size == 0 || buffer.try_reserve_exact(size).is_err() {
        return std::ptr::null_mut();
    }
    buffer.resize(size, 0);
    let address = buffer.as_mut_ptr();
    BUFFERS.with(|buffers| buffers.borrow_mut().push(buffer));
    address
}

#[no_mangle]
pub extern "C" fn demo_run(buffer: *const u8) -> u32 {
    init();
    let bytes = BUFFERS.with(|buffers| {
        let mut buffers = buffers.borrow_mut();
        let index = buffers.iter().position(|b| b.as_ptr() == buffer)?;
        Some(buffers.swap_remove(index))
    });
    let Some(text) = bytes.and_then(|b| String::from_utf8(b).ok()) else {
        log("demo_run: invalid config buffer");
        return 0;
    };
    let mut lines = text.lines();
    let (Some(clip_url), Some(surface_s), Some(dur_s), Some(seek_after_s), Some(seek_to_s)) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        log("demo_run: expected 5 config lines");
        return 0;
    };
    let Ok(video_surface_id) = surface_s.parse::<u32>() else {
        log("demo_run: invalid video_surface_id");
        return 0;
    };
    let Ok(duration_limit_ms) = dur_s.parse::<i64>() else {
        log("demo_run: invalid duration_limit_ms");
        return 0;
    };
    let Ok(seek_after_ms) = seek_after_s.parse::<i64>() else {
        log("demo_run: invalid seek_after_ms");
        return 0;
    };
    let Ok(seek_to_ms) = seek_to_s.parse::<i64>() else {
        log("demo_run: invalid seek_to_ms");
        return 0;
    };

    log(&format!(
        "config: clip_url={clip_url} surface_id={video_surface_id} duration_limit_ms={duration_limit_ms} \
         seek_after_ms={seek_after_ms} seek_to_ms={seek_to_ms}"
    ));
    let url = clip_url.to_string();
    PENDING_CONFIG.with(|slot| {
        *slot.borrow_mut() = Some(Config {
            video_surface_id,
            duration_limit_ms,
            seek_after_ms,
            seek_to_ms,
        });
    });
    if !start_fetch(&url) {
        return 0;
    }
    1
}
