"""Prepare or verify the WAVs listed in the local evaluation manifest."""
import argparse
from collections import Counter
from contextlib import ExitStack
from dataclasses import dataclass
import hashlib
import io
import json
import os
from pathlib import Path
import re
import struct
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
MIN_EVALUATION_FRAMES = RATE // 5 + 2048
CORPUS_HASH_KEYS = ("manifest_entries_sha256", "corpus_sha256")
RERUN = "Rerun evaluate.py with the current scripts."


def parse_entries(text):
    rows = []
    for line in text.splitlines():
        cells = [cell.strip() for cell in line.split("|")]
        if len(cells) < 2 or not cells[1].endswith(".wav"):
            continue
        if (len(cells) != 7 or not re.fullmatch(r"[\w-]+\.wav", cells[1])
                or not re.fullmatch(r"[\w-]+(?:/[\w-]+)+\.wav", cells[2])
                or not re.fullmatch(r"[0-9a-f]{64}", cells[3])):
            raise ValueError(f"Invalid manifest row: {line}")
        rows.append(tuple(cells[1:4]))
    groups = Counter(member.split("/")[0] for _, member, _ in rows)
    if (groups != dict.fromkeys(ARCHIVES, 4)
            or len({name.casefold() for name, _, _ in rows}) != len(rows)
            or len({member.casefold() for _, member, _ in rows}) != len(rows)):
        raise ValueError("Expected four unique WAVs per source group in MANIFEST.md")
    return rows


def entries():
    return parse_entries(MANIFEST.read_text(encoding="utf-8"))


def check_riff(data, path):
    if (len(data) < 12 or data[:4] != b"RIFF" or data[8:12] != b"WAVE"
            or int.from_bytes(data[4:8], "little") + 8 != len(data)):
        raise ValueError(f"Invalid or truncated RIFF WAV: {path}")


def read_pcm_bytes(data, path):
    check_riff(data, path)
    offset = 12
    found = set()
    while offset + 8 <= len(data):
        chunk, size = struct.unpack_from("<4sI", data, offset)
        start = offset + 8
        stop = start + size
        if stop > len(data):
            raise ValueError(f"Truncated WAV chunk: {path}")
        if chunk in (b"fmt ", b"data"):
            if chunk in found:
                raise ValueError(f"Duplicate {chunk.decode('ascii').strip()} WAV chunk: {path}")
            found.add(chunk)
        if chunk == b"fmt ":
            if size < 16:
                raise ValueError(f"Truncated WAV format: {path}")
            encoding, channels, rate, byte_rate, alignment, bits = struct.unpack_from("<HHIIHH", data, start)
            if (channels, rate, byte_rate, alignment, bits) != (1, RATE, RATE * 2, 2, 16):
                raise ValueError(f"Expected mono {RATE} Hz 16-bit PCM WAV: {path}")
            if encoding == 0xFFFE:
                if size < 40:
                    raise ValueError(f"Truncated extensible PCM format: {path}")
                extension_size, valid_bits = struct.unpack_from("<HH", data, start + 16)
                if extension_size != size - 18:
                    raise ValueError(f"Invalid extensible PCM format size: {path}")
                if valid_bits != 16:
                    raise ValueError(f"Expected 16 valid bits in extensible PCM WAV: {path}")
        if chunk == b"data" and size % 2:
            raise ValueError(f"Unaligned PCM data chunk: {path}")
        offset = stop + size % 2
    if offset != len(data):
        raise ValueError(f"Invalid WAV chunk boundary: {path}")
    with wave.open(io.BytesIO(data), "rb") as wav:
        if (wav.getnchannels(), wav.getsampwidth(), wav.getframerate()) != (1, 2, RATE):
            raise ValueError(f"Expected mono {RATE} Hz PCM16: {path}")
        frames = wav.readframes(wav.getnframes())
        if not frames or len(frames) != 2 * wav.getnframes():
            raise ValueError(f"Empty or truncated WAV: {path}")
        return frames


def read_pcm(path):
    return read_pcm_bytes(path.read_bytes(), path)


def read_scored_pcm(path, row):
    if "output_pcm_sha256" not in row:
        raise ValueError(f"Result row for {path} lacks output_pcm_sha256. {RERUN}")
    pcm = read_pcm(path)
    if len(pcm) != row["samples"] * 2:
        raise ValueError(f"Scored WAV length mismatch: {path}")
    actual = hashlib.sha256(pcm).hexdigest()
    if actual != row["output_pcm_sha256"]:
        raise ValueError(f"Scored WAV PCM hash mismatch: {path} has {actual}, results expect {row['output_pcm_sha256']}")
    return pcm


def corpus_identity(environment, label):
    present = [key for key in CORPUS_HASH_KEYS if key in environment]
    if len(present) != 1:
        raise ValueError(f"{label} lacks a corpus fingerprint ({' or '.join(CORPUS_HASH_KEYS)}). {RERUN}")
    return present[0], environment[present[0]]


def fingerprint(rows):
    encoded = json.dumps(rows, ensure_ascii=True, separators=(",", ":")).encode("ascii")
    return hashlib.sha256(encoded).hexdigest()


def converted_wav(data):
    check_riff(data, "corpus source")
    with warnings.catch_warnings():
        warnings.filterwarnings("error", category=wavfile.WavFileWarning)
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


@dataclass(frozen=True)
class Clip:
    source: Path
    group: str
    output_id: str
    sha256: str

    def read(self):
        data = self.source.read_bytes()
        if hashlib.sha256(data).hexdigest() != self.sha256:
            raise ValueError(f"SHA-256 mismatch: {self.source}")
        return read_pcm_bytes(data, self.source)

    def snapshot(self, directory):
        path = directory / f"{self.output_id}.wav"
        pcm = self.read()
        with wave.open(str(path), "wb") as output:
            output.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
            output.writeframes(pcm)
        return path


def load_corpus(directory):
    if directory is None:
        rows = entries()
        clips = [Clip(CORPUS / name, member.split("/")[0], Path(name).stem, digest)
                 for name, member, digest in rows]
        # Only the selected WAVs count; prose and row order in MANIFEST.md do not.
        return clips, {"manifest_entries_sha256": fingerprint(sorted(rows))}

    paths = sorted((path for path in directory.resolve(strict=True).iterdir()
                    if path.is_file() and path.suffix.lower() == ".wav"), key=lambda path: path.name)
    if not paths:
        raise ValueError(f"No WAV files in corpus directory: {directory}")

    clips = []
    for index, path in enumerate(paths, 1):
        data = path.read_bytes()
        if len(read_pcm_bytes(data, path)) // 2 < MIN_EVALUATION_FRAMES:
            raise ValueError(f"Expected at least {MIN_EVALUATION_FRAMES} frames: {path}")
        clips.append(Clip(path, "カスタム", f"{index:04d}", hashlib.sha256(data).hexdigest()))
    return clips, {"corpus_sha256": fingerprint([(clip.source.name, clip.sha256) for clip in clips])}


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
