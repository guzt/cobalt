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
"""Generates synthetic 60 s clear sample clips for the Wasm player demo.

  cobalt/demos/content/wasm-player-demo/make_clip.py

Uses ffmpeg to synthesize a 1280x720 30 fps testsrc2 clip with a large
burned-in PTS timecode and a 440 Hz stereo audio tone (48 kHz), with a key
frame every 2 seconds, in two codec forms:

  - vp9_opus: clip_vp9_opus.bin  (VP9 + Opus, with 19-byte OpusHead)
  - h264_aac: clip_h264_aac.bin  (H.264 Annex B with SPS/PPS on key frames +
                                  ADTS-framed AAC, with AudioSpecificConfig)

Binary format ("CWPD0001", little-endian):
  header:
    8B   magic = b"CWPD0001"
    i64  duration_us
    u32  audio_codec (media::AudioCodec: 1=AAC, 4=OPUS)
    u32  audio_channels
    u32  audio_sample_rate
    u32  audio_bits_per_sample
    u16  audio_mime_len, bytes audio_mime
    u16  audio_config_len, bytes audio_specific_config
    u32  video_codec (media::VideoCodec: 1=H264, 8=VP9)
    i32  video_width
    i32  video_height
    u16  video_mime_len, bytes video_mime
    u32  sample_count
  samples (repeated sample_count times):
    u8   media_type (0=AUDIO, 1=VIDEO)
    u8   flags (bit 0 = is_key_frame)
    i64  timestamp_us
    i64  discard_front_us
    u32  size
    size bytes payload
"""

import argparse
import os
import shutil
import struct
import subprocess
import sys
import tempfile

_DEMO_DIR = os.path.dirname(os.path.realpath(__file__))
_MAGIC = b'CWPD0001'

# Values from cobalt/wasm/idl/media.widl.
_AUDIO_CODEC_AAC = 1
_AUDIO_CODEC_OPUS = 4
_VIDEO_CODEC_H264 = 1
_VIDEO_CODEC_VP9 = 8

# Sampling frequency index table from ISO/IEC 14496-3 Table 1.18.
_AAC_SAMPLE_RATES = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000,
    11025, 8000, 7350
]

# EBML / Matroska element IDs.
_EBML_SEGMENT = 0x18538067
_EBML_INFO = 0x1549A966
_EBML_TIMECODE_SCALE = 0x2AD7B1
_EBML_TRACKS = 0x1654AE6B
_EBML_TRACK_ENTRY = 0xAE
_EBML_TRACK_NUMBER = 0xD7
_EBML_TRACK_TYPE = 0x83
_EBML_CODEC_PRIVATE = 0x63A2
_EBML_CODEC_DELAY = 0x56AA
_EBML_CLUSTER = 0x1F43B675
_EBML_CLUSTER_TIMECODE = 0xE7
_EBML_SIMPLE_BLOCK = 0xA3
_EBML_BLOCK_GROUP = 0xA0
_EBML_BLOCK = 0xA1
_EBML_REFERENCE_BLOCK = 0xFB
_EBML_DISCARD_PADDING = 0x75A2


def _read_vint_id(buf, pos):
  """Reads an EBML element ID (keeps marker bit)."""
  first = buf[pos]
  if first == 0:
    raise ValueError(f'invalid EBML ID at offset {pos}')
  mask = 0x80
  length = 1
  while (first & mask) == 0:
    mask >>= 1
    length += 1
  val = 0
  for i in range(length):
    val = (val << 8) | buf[pos + i]
  return val, pos + length


def _read_vint_size(buf, pos):
  """Reads an EBML VINT size (strips marker bit). Returns (size_or_None, pos)."""
  first = buf[pos]
  if first == 0:
    raise ValueError(f'invalid EBML size at offset {pos}')
  mask = 0x80
  length = 1
  while (first & mask) == 0:
    mask >>= 1
    length += 1
  val = first & (mask - 1)
  all_ones = (1 << (7 * length)) - 1
  for i in range(1, length):
    val = (val << 8) | buf[pos + i]
  if val == all_ones:
    return None, pos + length
  return val, pos + length


def _iter_elements(buf, start, end):
  """Yields (elem_id, data_start, data_end) for EBML elements in [start, end)."""
  pos = start
  while pos < end:
    elem_id, pos = _read_vint_id(buf, pos)
    size, pos = _read_vint_size(buf, pos)
    if size is None:
      elem_end = end
    else:
      elem_end = min(pos + size, end)
    yield elem_id, pos, elem_end
    if size is None:
      break
    pos = elem_end


def _read_uint(buf, start, end):
  val = 0
  for b in buf[start:end]:
    val = (val << 8) | b
  return val


def _parse_block(buf, start, end, is_simple_block):
  """Parses a Matroska Block / SimpleBlock.
  Returns (track_num, rel_timecode, is_key_frame, payload_bytes)."""
  track_num, pos = _read_vint_size(buf, start)
  rel_tc = struct.unpack('>h', buf[pos:pos + 2])[0]
  flags = buf[pos + 2]
  pos += 3
  lacing = (flags >> 1) & 0x03
  if lacing != 0:
    raise ValueError(f'unsupported Matroska lacing mode {lacing}')
  is_key = bool(flags & 0x80) if is_simple_block else False
  return track_num, rel_tc, is_key, bytes(buf[pos:end])


def _parse_matroska(path):
  """Extracts tracks and samples from a WebM or Matroska file."""
  with open(path, 'rb') as f:
    buf = f.read()

  timecode_scale_ns = 1_000_000  # Matroska default: 1 ms
  tracks = {}  # track_number -> dict
  samples = []  # list of (track_type, timestamp_us, is_key, payload)

  for elem_id, s, e in _iter_elements(buf, 0, len(buf)):
    if elem_id != _EBML_SEGMENT:
      continue
    for seg_id, ss, se in _iter_elements(buf, s, e):
      if seg_id == _EBML_INFO:
        for info_id, is_, ie in _iter_elements(buf, ss, se):
          if info_id == _EBML_TIMECODE_SCALE:
            timecode_scale_ns = _read_uint(buf, is_, ie)
      elif seg_id == _EBML_TRACKS:
        for tr_id, ts, te in _iter_elements(buf, ss, se):
          if tr_id != _EBML_TRACK_ENTRY:
            continue
          info = {'number': 0, 'type': 0, 'codec_private': b'', 'codec_delay': 0}
          for f_id, fs, fe in _iter_elements(buf, ts, te):
            if f_id == _EBML_TRACK_NUMBER:
              info['number'] = _read_uint(buf, fs, fe)
            elif f_id == _EBML_TRACK_TYPE:
              info['type'] = _read_uint(buf, fs, fe)
            elif f_id == _EBML_CODEC_PRIVATE:
              info['codec_private'] = bytes(buf[fs:fe])
            elif f_id == _EBML_CODEC_DELAY:
              info['codec_delay'] = _read_uint(buf, fs, fe)
          tracks[info['number']] = info
      elif seg_id == _EBML_CLUSTER:
        cluster_tc = 0
        for cl_id, cs, ce in _iter_elements(buf, ss, se):
          if cl_id == _EBML_CLUSTER_TIMECODE:
            cluster_tc = _read_uint(buf, cs, ce)
          elif cl_id == _EBML_SIMPLE_BLOCK:
            tnum, rel_tc, is_key, payload = _parse_block(buf, cs, ce, True)
            tr = tracks.get(tnum)
            if not tr:
              continue
            ts_us = ((cluster_tc + rel_tc) * timecode_scale_ns) // 1000
            samples.append((tr['type'], ts_us, is_key, payload))
          elif cl_id == _EBML_BLOCK_GROUP:
            block_data = None
            has_ref = False
            for bg_id, bs, be in _iter_elements(buf, cs, ce):
              if bg_id == _EBML_BLOCK:
                block_data = _parse_block(buf, bs, be, False)
              elif bg_id == _EBML_REFERENCE_BLOCK:
                has_ref = True
            if block_data is not None:
              tnum, rel_tc, _, payload = block_data
              tr = tracks.get(tnum)
              if tr:
                ts_us = ((cluster_tc + rel_tc) * timecode_scale_ns) // 1000
                samples.append((tr['type'], ts_us, not has_ref, payload))

  return tracks, samples


def _parse_avcc(avcc):
  """Parses ISO/IEC 14496-15 AVCDecoderConfigurationRecord.
  Returns (nal_length_size, sps_list, pps_list)."""
  if len(avcc) < 7 or avcc[0] != 1:
    raise ValueError('invalid avcC CodecPrivate')
  nal_len_size = (avcc[4] & 0x03) + 1
  pos = 5
  num_sps = avcc[pos] & 0x1F
  pos += 1
  sps_list = []
  for _ in range(num_sps):
    sps_len = struct.unpack('>H', avcc[pos:pos + 2])[0]
    pos += 2
    sps_list.append(avcc[pos:pos + sps_len])
    pos += sps_len
  num_pps = avcc[pos]
  pos += 1
  pps_list = []
  for _ in range(num_pps):
    pps_len = struct.unpack('>H', avcc[pos:pos + 2])[0]
    pos += 2
    pps_list.append(avcc[pos:pos + pps_len])
    pos += pps_len
  return nal_len_size, sps_list, pps_list


def _avcc_sample_to_annexb(payload, nal_len_size, sps_list, pps_list,
                           is_key_frame):
  """Converts an AVCC length-prefixed H.264 access unit into Annex B, ensuring
  SPS and PPS NALUs precede every key frame."""
  start_code = b'\x00\x00\x00\x01'
  nalus = []
  pos = 0
  end = len(payload)
  while pos + nal_len_size <= end:
    nalu_len = int.from_bytes(payload[pos:pos + nal_len_size], 'big')
    pos += nal_len_size
    if nalu_len == 0 or pos + nalu_len > end:
      break
    nalus.append(payload[pos:pos + nalu_len])
    pos += nalu_len

  has_sps = any((n[0] & 0x1F) == 7 for n in nalus)
  has_pps = any((n[0] & 0x1F) == 8 for n in nalus)

  out = bytearray()
  if is_key_frame and (not has_sps or not has_pps):
    for sps in sps_list:
      out += start_code + sps
    for pps in pps_list:
      out += start_code + pps
  for nalu in nalus:
    out += start_code + nalu
  return bytes(out)


def _adts_header(raw_len, audio_object_type, sample_rate, channels):
  """Builds a 7-byte ADTS header (ISO/IEC 13818-7) for one raw AAC frame."""
  sr_idx = _AAC_SAMPLE_RATES.index(sample_rate)
  profile = audio_object_type - 1  # AAC-LC (2) -> 1
  frame_len = raw_len + 7
  return bytes([
      0xFF,
      0xF1,  # MPEG-4, Layer 0, no CRC
      ((profile & 0x03) << 6) | ((sr_idx & 0x0F) << 2) | ((channels >> 2) & 1),
      ((channels & 0x03) << 6) | ((frame_len >> 11) & 0x03),
      (frame_len >> 3) & 0xFF,
      ((frame_len & 0x07) << 5) | 0x1F,
      0xFC,
  ])


def _aac_audio_specific_config(audio_object_type, sample_rate, channels):
  """Builds a 2-byte ISO/IEC 14496-3 AudioSpecificConfig."""
  sr_idx = _AAC_SAMPLE_RATES.index(sample_rate)
  bits = ((audio_object_type & 0x1F) << 11) | ((sr_idx & 0x0F) << 7) | (
      (channels & 0x0F) << 3)
  return struct.pack('>H', bits)


def _opus_head(channels, sample_rate, pre_skip=312):
  """Builds a 19-byte RFC 7845 OpusHead header."""
  return struct.pack('<8sBBHIhB', b'OpusHead', 1, channels, pre_skip,
                     sample_rate, 0, 0)


def _write_clip(path, duration_us, audio_codec, audio_channels,
                audio_sample_rate, audio_bits_per_sample, audio_mime,
                audio_config, video_codec, video_width, video_height,
                video_mime, packed_samples):
  audio_mime_b = audio_mime.encode('utf-8')
  video_mime_b = video_mime.encode('utf-8')
  with open(path + '.tmp', 'wb') as f:
    f.write(_MAGIC)
    f.write(
        struct.pack('<qIIIIH', duration_us, audio_codec, audio_channels,
                    audio_sample_rate, audio_bits_per_sample,
                    len(audio_mime_b)))
    f.write(audio_mime_b)
    f.write(struct.pack('<H', len(audio_config)))
    f.write(audio_config)
    f.write(
        struct.pack('<IiiH', video_codec, video_width, video_height,
                    len(video_mime_b)))
    f.write(video_mime_b)
    f.write(struct.pack('<I', len(packed_samples)))
    for media_type, is_key, ts_us, discard_front_us, data in packed_samples:
      flags = 1 if is_key else 0
      f.write(
          struct.pack('<BBqqI', media_type, flags, ts_us, discard_front_us,
                      len(data)))
      f.write(data)
  os.replace(path + '.tmp', path)


def _video_filter(label):
  # Large high-contrast timecode overlay so screenshots match media_time easily.
  return (
      f"drawtext=text='{label}  T=%{{pts\\:flt}}s':"
      'x=(w-text_w)/2:y=48:fontsize=64:fontcolor=white:'
      'box=1:boxcolor=black@0.8:boxborderw=14'
  )


def _check_encoders(ffmpeg_bin):
  out = subprocess.check_output([ffmpeg_bin, '-hide_banner', '-encoders'],
                                text=True,
                                stderr=subprocess.STDOUT)
  return {
      'vp9_opus': ('libvpx-vp9' in out and 'libopus' in out),
      'h264_aac': ('libx264' in out and ' aac ' in out),
  }


def _generate_vp9_opus(ffmpeg_bin, duration_s, output_path):
  with tempfile.TemporaryDirectory() as tmpdir:
    webm_path = os.path.join(tmpdir, 'clip.webm')
    cmd = [
        ffmpeg_bin,
        '-y',
        '-hide_banner',
        '-loglevel',
        'error',
        '-f',
        'lavfi',
        '-i',
        f'testsrc2=size=1280x720:rate=30:duration={duration_s}',
        '-f',
        'lavfi',
        '-i',
        f'sine=frequency=440:sample_rate=48000:duration={duration_s}',
        '-vf',
        _video_filter('VP9+OPUS'),
        '-af',
        'aformat=channel_layouts=stereo',
        '-c:v',
        'libvpx-vp9',
        '-b:v',
        '600k',
        '-deadline',
        'realtime',
        '-cpu-used',
        '6',
        '-row-mt',
        '1',
        '-threads',
        '8',
        '-pix_fmt',
        'yuv420p',
        '-color_primaries',
        'bt709',
        '-color_trc',
        'bt709',
        '-colorspace',
        'bt709',
        '-color_range',
        'tv',
        '-g',
        '60',
        '-keyint_min',
        '60',
        '-force_key_frames',
        'expr:gte(t,n_forced*2)',
        '-c:a',
        'libopus',
        '-ar',
        '48000',
        '-ac',
        '2',
        '-b:a',
        '64k',
        '-f',
        'webm',
        webm_path,
    ]
    subprocess.run(cmd, check=True)
    tracks, samples = _parse_matroska(webm_path)

  audio_track = next(t for t in tracks.values() if t['type'] == 2)
  opus_head = audio_track['codec_private']
  if len(opus_head) < 19 or not opus_head.startswith(b'OpusHead'):
    opus_head = _opus_head(2, 48000)

  packed = []
  video_keys = 0
  audio_count = 0
  video_count = 0
  for tr_type, ts_us, is_key, payload in samples:
    if ts_us < 0 or not payload:
      continue
    if tr_type == 2:  # Matroska audio
      packed.append((0, True, ts_us, 0, payload))
      audio_count += 1
    elif tr_type == 1:  # Matroska video
      packed.append((1, is_key, ts_us, 0, payload))
      video_count += 1
      if is_key:
        video_keys += 1

  _write_clip(
      output_path,
      duration_us=duration_s * 1_000_000,
      audio_codec=_AUDIO_CODEC_OPUS,
      audio_channels=2,
      audio_sample_rate=48000,
      audio_bits_per_sample=16,
      audio_mime='audio/webm; codecs="opus"',
      audio_config=opus_head,
      video_codec=_VIDEO_CODEC_VP9,
      video_width=1280,
      video_height=720,
      video_mime='video/webm; codecs="vp09.00.31.08"',
      packed_samples=packed,
  )
  size = os.path.getsize(output_path)
  print(f'make_clip: wrote {output_path} ({size} bytes): '
        f'audio={audio_count} OpusHead={opus_head.hex()} '
        f'video={video_count} keyframes={video_keys}')


def _generate_h264_aac(ffmpeg_bin, duration_s, output_path):
  with tempfile.TemporaryDirectory() as tmpdir:
    mkv_path = os.path.join(tmpdir, 'clip.mkv')
    cmd = [
        ffmpeg_bin,
        '-y',
        '-hide_banner',
        '-loglevel',
        'error',
        '-f',
        'lavfi',
        '-i',
        f'testsrc2=size=1280x720:rate=30:duration={duration_s}',
        '-f',
        'lavfi',
        '-i',
        f'sine=frequency=440:sample_rate=48000:duration={duration_s}',
        '-vf',
        _video_filter('H264+AAC'),
        '-af',
        'aformat=channel_layouts=stereo',
        '-c:v',
        'libx264',
        '-profile:v',
        'main',
        '-level',
        '3.1',
        '-preset',
        'fast',
        '-crf',
        '28',
        '-bf',
        '0',
        '-pix_fmt',
        'yuv420p',
        '-color_primaries',
        'bt709',
        '-color_trc',
        'bt709',
        '-colorspace',
        'bt709',
        '-color_range',
        'tv',
        '-g',
        '60',
        '-keyint_min',
        '60',
        '-sc_threshold',
        '0',
        '-force_key_frames',
        'expr:gte(t,n_forced*2)',
        '-c:a',
        'aac',
        '-profile:a',
        'aac_low',
        '-ar',
        '48000',
        '-ac',
        '2',
        '-b:a',
        '96k',
        '-f',
        'matroska',
        mkv_path,
    ]
    subprocess.run(cmd, check=True)
    tracks, samples = _parse_matroska(mkv_path)

  audio_track = next(t for t in tracks.values() if t['type'] == 2)
  video_track = next(t for t in tracks.values() if t['type'] == 1)
  asc = audio_track['codec_private']
  if len(asc) < 2:
    asc = _aac_audio_specific_config(2, 48000, 2)
  nal_len_size, sps_list, pps_list = _parse_avcc(video_track['codec_private'])

  packed = []
  video_keys = 0
  audio_count = 0
  video_count = 0
  for tr_type, ts_us, is_key, payload in samples:
    if ts_us < 0 or not payload:
      continue
    if tr_type == 2:  # Matroska audio (raw AAC -> wrap with 7-byte ADTS)
      adts_frame = _adts_header(len(payload), 2, 48000, 2) + payload
      packed.append((0, True, ts_us, 0, adts_frame))
      audio_count += 1
    elif tr_type == 1:  # Matroska video (AVCC -> Annex B with SPS/PPS on keys)
      annexb = _avcc_sample_to_annexb(payload, nal_len_size, sps_list, pps_list,
                                      is_key)
      packed.append((1, is_key, ts_us, 0, annexb))
      video_count += 1
      if is_key:
        video_keys += 1

  _write_clip(
      output_path,
      duration_us=duration_s * 1_000_000,
      audio_codec=_AUDIO_CODEC_AAC,
      audio_channels=2,
      audio_sample_rate=48000,
      audio_bits_per_sample=16,
      audio_mime='audio/mp4; codecs="mp4a.40.2"',
      audio_config=asc,
      video_codec=_VIDEO_CODEC_H264,
      video_width=1280,
      video_height=720,
      video_mime='video/mp4; codecs="avc1.4d401f"',
      packed_samples=packed,
  )
  size = os.path.getsize(output_path)
  print(f'make_clip: wrote {output_path} ({size} bytes): '
        f'audio={audio_count} AudioSpecificConfig={asc.hex()} '
        f'video={video_count} keyframes={video_keys} '
        f'sps={len(sps_list)} pps={len(pps_list)}')


def main(argv):
  parser = argparse.ArgumentParser(
      description='Generate synthetic VP9+Opus and H.264+AAC sample clips.')
  parser.add_argument(
      '--duration',
      type=int,
      default=60,
      help='clip duration in seconds (default: 60)')
  parser.add_argument(
      '--forms',
      default='vp9_opus,h264_aac',
      help='comma-separated clip forms to generate (default: vp9_opus,h264_aac)')
  parser.add_argument(
      '--output-dir',
      default=_DEMO_DIR,
      help='directory to write clip_*.bin files (default: demo directory)')
  args = parser.parse_args(argv)

  ffmpeg_bin = shutil.which('ffmpeg')
  if not ffmpeg_bin:
    print('make_clip: error: ffmpeg not found on PATH', file=sys.stderr)
    return 1

  supported = _check_encoders(ffmpeg_bin)
  os.makedirs(args.output_dir, exist_ok=True)
  forms = [f.strip() for f in args.forms.split(',') if f.strip()]
  generated = 0
  for form in forms:
    if form == 'vp9_opus':
      if not supported['vp9_opus']:
        print('make_clip: skipping vp9_opus (libvpx-vp9 or libopus missing)',
              file=sys.stderr)
        continue
      _generate_vp9_opus(ffmpeg_bin, args.duration,
                         os.path.join(args.output_dir, 'clip_vp9_opus.bin'))
      generated += 1
    elif form == 'h264_aac':
      if not supported['h264_aac']:
        print('make_clip: skipping h264_aac (libx264 or aac missing)',
              file=sys.stderr)
        continue
      _generate_h264_aac(ffmpeg_bin, args.duration,
                         os.path.join(args.output_dir, 'clip_h264_aac.bin'))
      generated += 1
    else:
      print(f'make_clip: error: unknown form {form!r}', file=sys.stderr)
      return 1

  if generated == 0:
    print('make_clip: error: no clip forms could be generated', file=sys.stderr)
    return 1
  return 0


if __name__ == '__main__':
  sys.exit(main(sys.argv[1:]))
