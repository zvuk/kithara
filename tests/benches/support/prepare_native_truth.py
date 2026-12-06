"""Prepare legal WAV/AAC inputs and independent PCM; no benchmark arm is an oracle.

Usage: python3 prepare_native_truth.py OUTPUT_DIR FDK_REFERENCE [--apple]
Compile native_fdk_truth.cpp against the admitted published FDK headers/library
first. FDK_REFERENCE is that executable; SDK acquisition is deliberately external.
"""

import hashlib
import json
import math
from pathlib import Path
import struct
import subprocess
import sys
import wave


def run(arguments):
    return subprocess.run(arguments, check=True, capture_output=True, text=True, timeout=120)


def main():
    if len(sys.argv) not in (3, 4) or (len(sys.argv) == 4 and sys.argv[3] != "--apple") or sys.byteorder != "little":
        raise SystemExit("expected OUTPUT_DIR FDK_REFERENCE [--apple] on a little-endian host")
    root = Path(sys.argv[1]).resolve()
    root.mkdir(parents=True, exist_ok=True)
    reference = Path(sys.argv[2]).resolve()
    outcomes = []
    for rate in (44100, 48000):
        wav = root / f"tone-{rate}.wav"
        samples = [int(12000 * math.sin(2 * math.pi * frequency * i / rate))
                   for i in range(rate * 2) for frequency in (997, 503)]
        with wave.open(str(wav), "wb") as writer:
            writer.setnchannels(2)
            writer.setsampwidth(2)
            writer.setframerate(rate)
            writer.writeframes(struct.pack("<" + "h" * len(samples), *samples))
        (root / f"tone-{rate}.f32").write_bytes(
            b"".join(struct.pack("<f", sample / 32768) for sample in samples))
        aac = root / f"tone-{rate}.aac"
        run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(wav),
             "-c:a", "aac", "-b:a", "192k", "-f", "adts", str(aac)])
        run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(aac),
             "-c:a", "pcm_f32le", "-f", "f32le", str(root / f"aac-{rate}.f32")])
        if len(sys.argv) == 4:
            run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-c:a", "aac_at",
                 "-i", str(aac), "-c:a", "pcm_f32le", "-f", "f32le", str(root / f"apple-{rate}.f32")])
        receipt = run([str(reference), str(aac), str(root / f"fdk-{rate}.f32")])
        outcomes.append({"rate": rate, "native_fdk": receipt.stderr.strip()})
    files = {path.name: {"sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                        "bytes": path.stat().st_size}
             for path in sorted(root.iterdir()) if path.suffix in (".wav", ".aac", ".f32")}
    manifest = {"origin": "authored WAV; independent FFmpeg AAC PCM; separate public FDK C API with native outputDelay trim; s16/32768 -> f32",
                "ffmpeg": run(["ffmpeg", "-version"]).stdout.splitlines()[0],
                "fdk_reference_sha256": hashlib.sha256(reference.read_bytes()).hexdigest(),
                "outcomes": outcomes, "files": files}
    (root / "truth-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(root / "truth-manifest.json")


if __name__ == "__main__":
    main()
