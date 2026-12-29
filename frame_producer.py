#  Copyright (C) 2026 Andika Wasisto
#
#  This file is part of camentropy.
#
#  camentropy is free software: you can redistribute it and/or modify it under
#  the terms of the GNU Affero General Public License as published by the Free
#  Software Foundation, either version 3 of the License, or (at your option)
#  any later version.
#
#  camentropy is distributed in the hope that it will be useful, but WITHOUT
#  ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
#  FITNESS FOR A PARTICULAR PURPOSE.  See the GNU Affero General Public
#  License for more details.
#
#  You should have received a copy of the GNU Affero General Public License
#  along with camentropy.  If not, see <https://www.gnu.org/licenses/>.

"""Captures frames with picamera2 for camentropy, which embeds this script and runs it.

- stdin: one "row,col" line per pixel, then end of file.
- stdout: the sensor's color filter order ("RGGB", ...) or "mono" on one line. Then, per frame and per pixel in stdin
  order, two bytes of the packed image: the pixel's high 8 bits, and the byte it shares with its neighbor for the low
  4 bits of both. camentropy unpacks them.
"""
import gc
import mmap
import os
import sys
import time
import traceback

os.environ.setdefault("LIBCAMERA_LOG_LEVELS", "WARN")

import libcamera
import numpy as np
from picamera2 import Picamera2
from picamera2.allocators import LibcameraAllocator

WIDTH = 1920
HEIGHT = 1080
BIT_DEPTH = 12
BUFFERS = 6
STARTUP_SECONDS = 10
STALL_SECONDS = 5

CONTROLS = {
    "AeEnable": False,
    "AwbEnable": False,
    "ExposureTime": 16200,
    "AnalogueGain": 23.0,
    "FrameDurationLimits": (16600, 16600),
}


def fail(message):
    sys.stderr.write(f"frame_producer: {message}\n")
    sys.stderr.flush()
    os._exit(1)


def write_all(data):
    view = memoryview(data)
    while view:
        view = view[os.write(1, view):]


def main():
    pixels = np.array([line.split(",") for line in sys.stdin.read().split()], dtype=np.intp).reshape(-1, 2)
    rows, cols = pixels[:, 0], pixels[:, 1]

    camera = Picamera2()
    camera.allocator = LibcameraAllocator(camera.camera)
    modes = [m for m in camera.sensor_modes if m["size"] == (WIDTH, HEIGHT) and m["bit_depth"] == BIT_DEPTH]
    if not modes:
        fail(f"the sensor has no {WIDTH}x{HEIGHT} {BIT_DEPTH}-bit mode")
    raw_format = str(modes[0]["format"])
    config = camera.create_video_configuration(
        main={"size": (320, 180), "format": "YUV420"},
        raw={"size": (WIDTH, HEIGHT), "format": raw_format},
        sensor={"output_size": (WIDTH, HEIGHT), "bit_depth": BIT_DEPTH},
        controls=CONTROLS,
        buffer_count=BUFFERS,
        queue=False,
    )
    camera.configure(config)
    raw = camera.camera_configuration()["raw"]
    if raw["size"] != (WIDTH, HEIGHT) or raw["format"] != raw_format:
        fail(f"the camera gave {raw['size']} {raw['format']} instead of {(WIDTH, HEIGHT)} {raw_format}")

    pair = rows * raw["stride"] + cols // 2 * 3
    offsets = np.empty(2 * len(pixels), dtype=np.intp)
    offsets[0::2] = pair + cols % 2
    offsets[1::2] = pair + 2
    frame = bytearray(len(offsets))
    values = np.frombuffer(frame, dtype=np.uint8)
    raw_stream = camera.stream_map["raw"]
    images = {}

    last_frame = [time.monotonic() + STARTUP_SECONDS - STALL_SECONDS]

    def on_frame(buffers):
        try:
            buffer = buffers[raw_stream]
            if buffer.metadata.status != libcamera.FrameMetadata.Status.Success:
                return
            fd = buffer.planes[0].fd
            image = images.get(fd)
            if image is None:
                size = os.lseek(fd, 0, os.SEEK_END)
                if offsets.max() >= size:
                    fail(f"a pixel is outside the {size}-byte raw buffer")
                image = images[fd] = np.frombuffer(mmap.mmap(fd, size, mmap.MAP_SHARED, mmap.PROT_READ), dtype=np.uint8)
            np.take(image, offsets, out=values, mode="clip")
            write_all(frame)
            last_frame[0] = time.monotonic()
        except BaseException:
            traceback.print_exc()
            os._exit(1)

    filters = raw_format[1:5] if raw_format.startswith("S") else "mono"
    write_all(f"{filters}\n".encode())
    camera.allocator.acquire = on_frame
    camera.start()
    gc.freeze()

    while True:
        time.sleep(1)
        idle = time.monotonic() - last_frame[0]
        if idle > STALL_SECONDS:
            fail(f"no camera frame for {idle:.1f} s")


if __name__ == "__main__":
    try:
        main()
    except BaseException:
        traceback.print_exc()
        os._exit(1)
