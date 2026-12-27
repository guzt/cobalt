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

// The dedicated worker of the Wasm player demo. Instantiates player_demo.wasm
// via CobaltWebAssembly.instantiate(), watches CobaltWebAssembly.fault, and
// starts playback with the parameters provided by main.js.

'use strict';

let instance = null;
let isDone = false;

function log(text) {
  postMessage({type: 'log', text});
}

function done(ok) {
  if (!isDone) {
    isDone = true;
    postMessage({type: 'done', ok});
  }
}

function textAt(address, size) {
  const bytes = new Uint8Array(instance.exports.memory.buffer, address, size);
  return new TextDecoder().decode(bytes);
}

const demoImports = {
  log: (address, size) => log(textAt(address, size)),
  done: (ok) => done(ok !== 0),
};

async function run({
  wasmUrl,
  clipUrl,
  videoSurfaceId,
  durationLimitMs,
  seekAfterMs,
  seekToMs,
}) {
  if (typeof CobaltWebAssembly === 'undefined') {
    throw new Error(
        'CobaltWebAssembly is not defined: the demo needs a Cobalt that has ' +
        'the Cobalt Wasm IDL, and a page of https or of localhost');
  }
  const {major, minor} = CobaltWebAssembly.abiVersion;
  log(`the Cobalt Wasm ABI of the host is ${major}.${minor}`);

  if (CobaltWebAssembly.fault &&
      typeof CobaltWebAssembly.fault.then === 'function') {
    CobaltWebAssembly.fault.then((message) => {
      log(`CobaltWebAssembly.fault: ${message}`);
      done(false);
    });
  }

  const response = await fetch(wasmUrl);
  if (!response.ok) {
    throw new Error(`can't load ${wasmUrl}: HTTP status ${response.status}`);
  }
  const wasm = await response.arrayBuffer();
  const result = await CobaltWebAssembly.instantiate(wasm, {demo: demoImports});
  instance = result.instance;
  const app = instance.exports;

  const configText = [
    clipUrl,
    String(videoSurfaceId),
    String(durationLimitMs),
    String(seekAfterMs),
    String(seekToMs),
  ].join('\n') + '\n';
  const encoded = new TextEncoder().encode(configText);
  const buffer = app.demo_alloc(encoded.byteLength);
  if (buffer === 0) {
    throw new Error(`the app has no memory for ${encoded.byteLength} bytes`);
  }
  new Uint8Array(app.memory.buffer, buffer, encoded.byteLength).set(encoded);
  if (!app.demo_run(buffer)) {
    throw new Error('the app could not start playback');
  }
}

function fail(error) {
  if (typeof CobaltWebAssembly !== 'undefined' &&
      CobaltWebAssembly.faultMessage) {
    log(`CobaltWebAssembly.faultMessage: ${CobaltWebAssembly.faultMessage}`);
  }
  log(String(error));
  done(false);
  close();
}

onmessage = (event) => {
  if (event.data.type === 'start') {
    run(event.data).catch(fail);
  }
};
