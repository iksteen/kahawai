#!/usr/bin/env python3
"""Check that avenc_aac priming does not move fMP4 audio away from zero."""

import json
import math
from pathlib import Path
import subprocess
import tempfile

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst


def encode(output):
    Gst.init(None)
    pipeline = Gst.parse_launch(
        "audiotestsrc num-buffers=96 samplesperbuffer=1024 ! "
        "audio/x-raw,format=F32LE,channels=2,rate=48000 ! "
        "avenc_aac ! aacparse ! isofmp4mux ! filesink name=output"
    )
    pipeline.get_by_name("output").set_property("location", str(output))
    pipeline.set_state(Gst.State.PLAYING)
    try:
        message = pipeline.get_bus().timed_pop_filtered(
            20 * Gst.SECOND, Gst.MessageType.ERROR | Gst.MessageType.EOS
        )
        if message is None:
            raise SystemExit("Timed out encoding the AAC test tone")
        if message.type == Gst.MessageType.ERROR:
            error, detail = message.parse_error()
            raise SystemExit(f"{error.message}: {detail}")
    finally:
        pipeline.set_state(Gst.State.NULL)


def main():
    with tempfile.TemporaryDirectory() as directory:
        output = Path(directory) / "audio.mp4"
        encode(output)
        probe = json.loads(subprocess.check_output(
            [
                "ffprobe", "-v", "error", "-select_streams", "a:0",
                "-read_intervals", "%+#1", "-show_entries", "packet=pts_time",
                "-of", "json", str(output),
            ],
            text=True,
        ))
        first_pts = float(probe["packets"][0]["pts_time"])

    # The native AAC encoder needs 1,024 samples of priming at 48 kHz.
    # Older FFmpeg versions can omit the skip metadata and start at zero.
    if not math.isfinite(first_pts) or abs(first_pts) > 1024 / 48000 + 0.000001:
        raise SystemExit(f"First AAC packet is at {first_pts:.6f} s")
    print(f"OK: first AAC packet is at {first_pts:.6f} s")


if __name__ == "__main__":
    main()
