"""Prepare or verify the WAVs listed in the local evaluation manifest."""
import argparse
from contextlib import ExitStack
import hashlib
import io
import os
from pathlib import Path
import re
import warnings
import wave
from zipfile import ZipFile

import numpy as np
from scipy.io import wavfile
from scipy.signal import resample_poly

EVALUATION = Path(__file__).resolve().parents[1]
ROOT = EVALUATION.parent
CORPUS = EVALUATION / "corpus"
MANIFEST = EVALUATION / "MANIFEST.md"
ARCHIVES = {
    "ITAコーパス": "ITAコーパス読み上げ音声.zip",
    "MANAコーパス": "MANAコーパス読み上げ音声.zip",
    "声優統計コーパス": "声優統計コーパス読み上げ音声.zip",
}
RATE = 48000


def entries():
    rows = []
    for line in MANIFEST.read_text(encoding="utf-8").splitlines():
        match = re.fullmatch(r"\| ([\w-]+\.wav) \| ([\w/-]+\.wav) \| ([0-9a-f]{64}) \| .+", line)
        if match:
            rows.append(match.groups())
        elif re.match(r"\| [\w-]+\.wav ", line):
            raise ValueError(f"Invalid manifest row: {line}")
    if not 8 <= len(rows) <= 16 or len({row[0] for row in rows}) != len(rows):
        raise ValueError("Expected 8–16 unique WAV names in MANIFEST.md")
    return rows


def read_pcm(path):
    with wave.open(str(path), "rb") as wav:
        if (wav.getnchannels(), wav.getsampwidth(), wav.getframerate()) != (1, 2, RATE):
            raise ValueError(f"Expected mono {RATE} Hz PCM16: {path}")
        frames = wav.readframes(wav.getnframes())
        if not frames or len(frames) != 2 * wav.getnframes():
            raise ValueError(f"Empty or truncated WAV: {path}")
        return frames


def converted_wav(data):
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="Chunk \\(non-data\\) not understood.*",
                                category=wavfile.WavFileWarning)
        rate, samples = wavfile.read(io.BytesIO(data))
    if samples.ndim != 1:
        raise ValueError(f"Expected mono audio, got {samples.shape}")
    result = io.BytesIO()
    if rate == RATE and samples.dtype == np.int16:
        wavfile.write(result, RATE, samples.astype("<i2", copy=False))
        return result.getvalue()
    if rate != 96000 or samples.dtype not in (np.float32, np.int32):
        raise ValueError(f"Unsupported source format: {rate}, {samples.dtype}")
    samples = samples.astype(np.float64) / (2 ** 31 if samples.dtype == np.int32 else 1)
    if not np.all(np.isfinite(samples)):
        raise ValueError("Non-finite sample in source WAV")
    resampled = resample_poly(samples, 1, 2)
    scaled = np.rint(resampled * 32768)
    if np.any((scaled < -32768) | (scaled > 32767)):
        raise ValueError("Corpus conversion would clip")
    wavfile.write(result, RATE, scaled.astype("<i2"))
    return result.getvalue()


def verify():
    paths = []
    for name, _, expected in entries():
        path = CORPUS / name
        actual = hashlib.sha256(path.read_bytes()).hexdigest()
        if actual != expected:
            raise ValueError(f"SHA-256 mismatch: {path}: {actual}")
        read_pcm(path)
        paths.append(path)
    return paths


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=os.environ.get("MATSUKAZE_VOICE_DATA"),
                        help="Matsukaze root (default: MATSUKAZE_VOICE_DATA, if set).")
    parser.add_argument("--archives", action="store_true", help="Read selected members from ZIPs under --source.")
    parser.add_argument("--check-source", action="store_true", help="Also check reconversion of existing WAVs.")
    args = parser.parse_args()
    if (args.check_source or args.archives) and not args.source:
        parser.error("--check-source and --archives require --source")
    if args.archives:
        with ExitStack() as stack:
            archives = {group: stack.enter_context(ZipFile(args.source / group / name))
                        for group, name in ARCHIVES.items()}
            prepare(lambda member: read_archive(archives, member), args.check_source)
    elif args.source:
        prepare(lambda member: (args.source / member).read_bytes(), args.check_source)
    print(f"Verified {len(verify())} WAVs against {MANIFEST}")


def read_archive(archives, member):
    group, relative = member.split("/", 1)
    archive = archives[group]
    if group == "MANAコーパス":
        relative = "MANAコーパス読み上げ音声/" + relative
    # These ZIPs use CP932 for non-ASCII member names without the UTF-8 flag.
    legacy_name = relative.encode("cp932").decode("cp437")
    return archive.read(relative if relative in archive.namelist() else legacy_name)


def prepare(load_member, check_source):
    CORPUS.mkdir(exist_ok=True)
    for name, member, expected in entries():
        path = CORPUS / name
        if path.exists() and not check_source:
            continue
        data = converted_wav(load_member(member))
        if hashlib.sha256(data).hexdigest() != expected:
            raise ValueError(f"Converted SHA-256 mismatch: {member}")
        if not path.exists():
            with path.open("xb") as output:
                output.write(data)


if __name__ == "__main__":
    main()
