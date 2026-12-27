#!/usr/bin/env python3
# Copyright 2026 The Cobalt Authors. All Rights Reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
"""The static HTTP server of the Wasm player demo.

  cobalt/demos/content/wasm-player-demo/server.py [--port PORT]
"""

import argparse
import http.server
import os
import sys

_DEMO_DIR = os.path.dirname(os.path.realpath(__file__))


class Handler(http.server.SimpleHTTPRequestHandler):
  protocol_version = 'HTTP/1.1'
  extensions_map = dict(
      http.server.SimpleHTTPRequestHandler.extensions_map,
      **{
          '.wasm': 'application/wasm',
          '.bin': 'application/octet-stream',
      })

  def __init__(self, *args, **kwargs):
    super().__init__(*args, directory=_DEMO_DIR, **kwargs)

  def end_headers(self):
    self.send_header('Cache-Control', 'no-store')
    super().end_headers()


def main(argv):
  parser = argparse.ArgumentParser(
      description='The server of the Wasm player demo.')
  parser.add_argument(
      '--port',
      type=int,
      default=8000,
      help='port to listen on 127.0.0.1 (default: 8000)')
  args = parser.parse_args(argv)
  server = http.server.ThreadingHTTPServer(('127.0.0.1', args.port), Handler)
  print(
      f'The page of the demo: http://127.0.0.1:{args.port}/index.html',
      flush=True)
  try:
    server.serve_forever()
  except KeyboardInterrupt:
    pass
  return 0


if __name__ == '__main__':
  sys.exit(main(sys.argv[1:]))
