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

// The page of the Wasm player demo. Pairs one full-screen <video> element with
// the Wasm host player using setVideoSurfaceId() + an empty Blob URL, starts
// the dedicated worker that runs the guest module, and reports status in the
// DOM, document.title, and console with the prefix "wasm-player-demo:".
//
// URL parameters:
//   form=vp9_opus|h264_aac  clip codec form (default: vp9_opus)
//   duration=SECONDS        optional playback wall-time limit (default: 0 = EOS)
//   seek_after=SECONDS      seek after this many seconds of media time
//                           (default: 10; 0 disables the seek test)
//   seek_to=SECONDS         seek target in seconds (default: 30)
//   surface_id=N            positive video surface id (default: 1)

'use strict';

const statusElement = document.getElementById('status');
const logElement = document.getElementById('log');
const videoElement = document.getElementById('video');

const SILENCE_LIMIT_MS = 20000;
const MAX_VISIBLE_LINES = 14;

const visibleLines = [];
let finished = false;
let silenceTimer = 0;

function log(text) {
  visibleLines.push(text);
  if (visibleLines.length > MAX_VISIBLE_LINES) {
    visibleLines.shift();
  }
  logElement.textContent = visibleLines.join('\n');
  console.log('wasm-player-demo: ' + text);
}

function finish(ok) {
  if (finished) {
    return;
  }
  finished = true;
  clearTimeout(silenceTimer);
  const label = ok ? 'PASS' : 'FAIL';
  statusElement.textContent = label;
  statusElement.className = ok ? 'pass' : 'fail';
  document.title = label;
  console.log('wasm-player-demo: ' + label);
}

function waitForTheApp() {
  clearTimeout(silenceTimer);
  if (!finished) {
    silenceTimer = setTimeout(() => {
      log(`the app has said nothing for ${SILENCE_LIMIT_MS / 1000} s`);
      finish(false);
    }, SILENCE_LIMIT_MS);
  }
}

function numberParam(params, name, fallback) {
  const raw = params.get(name);
  if (raw === null || raw === '') {
    return fallback;
  }
  const parsed = Number(raw);
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : fallback;
}

const params = new URLSearchParams(location.search);
const form = params.get('form') || 'vp9_opus';
const clipFiles = {
  'vp9_opus': 'clip_vp9_opus.bin',
  'h264_aac': 'clip_h264_aac.bin',
};
const clipFile = clipFiles[form];
const durationLimitMs = Math.round(numberParam(params, 'duration', 0) * 1000);
const seekAfterMs = Math.round(numberParam(params, 'seek_after', 10) * 1000);
const seekToMs = Math.round(numberParam(params, 'seek_to', 30) * 1000);
const videoSurfaceId = Math.max(1, Math.floor(numberParam(params, 'surface_id', 1)));

if (!clipFile) {
  log(`unknown clip form: ${form} (expected vp9_opus or h264_aac)`);
  finish(false);
} else if (typeof videoElement.setVideoSurfaceId !== 'function') {
  log('HTMLVideoElement.setVideoSurfaceId is not defined');
  finish(false);
} else {
  const clipUrl = new URL(clipFile, location.href).href;
  log(`pairing <video> with setVideoSurfaceId(${videoSurfaceId}) and empty Blob src`);
  videoElement.setVideoSurfaceId(videoSurfaceId);
  videoElement.src = URL.createObjectURL(new Blob([]));

  statusElement.textContent = `Running (${form})`;
  const worker = new Worker('worker.js');
  worker.onmessage = (event) => {
    waitForTheApp();
    if (event.data.type === 'log') {
      log(event.data.text);
    } else if (event.data.type === 'done') {
      finish(event.data.ok);
    }
  };
  worker.onerror = (event) => {
    log('the worker has an error: ' + event.message);
    finish(false);
  };
  worker.postMessage({
    type: 'start',
    wasmUrl: 'player_demo.wasm',
    clipUrl,
    videoSurfaceId,
    durationLimitMs,
    seekAfterMs,
    seekToMs,
  });
  waitForTheApp();
}
