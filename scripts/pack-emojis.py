#!/usr/bin/env python3
"""Download the full Twemoji SVG set (CC-BY 4.0) and Unicode emoji-data catalog
and pack them into compact gzip bundles under assets/emojis/.
"""

import gzip
import io
import json
import os
import struct
import tarfile
import urllib.request
from pathlib import Path

TWEMOJI_TAR_URL = "https://github.com/jdecked/twemoji/archive/refs/heads/main.tar.gz"
EMOJI_DATA_URL = "https://raw.githubusercontent.com/iamcal/emoji-data/master/emoji.json"

CATEGORY_MAP = {
    "Smileys & Emotion": "smileys",
    "People & Body": "people",
    "Animals & Nature": "animals",
    "Food & Drink": "food",
    "Travel & Places": "travel",
    "Activities": "activities",
    "Objects": "objects",
    "Symbols": "symbols",
    "Flags": "flags",
}

ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "assets" / "emojis"


def unified_to_emoji(unified: str) -> str:
    return "".join(chr(int(part, 16)) for part in unified.split("-"))


def strip_fe0f(code: str) -> str:
    return "-".join(p for p in code.split("-") if p != "fe0f")


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    print("Downloading emoji.json...")
    with urllib.request.urlopen(EMOJI_DATA_URL, timeout=60) as resp:
        raw_catalog = json.loads(resp.read().decode("utf-8"))

    print("Downloading Twemoji archive...")
    with urllib.request.urlopen(TWEMOJI_TAR_URL, timeout=120) as resp:
        tar_bytes = resp.read()

    svgs: dict[str, bytes] = {}
    with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:gz") as tf:
        for member in tf.getmembers():
            if not member.isfile():
                continue
            if "/assets/svg/" not in member.name or not member.name.endswith(".svg"):
                continue
            key = os.path.basename(member.name)[:-4].lower()
            extracted = tf.extractfile(member)
            if extracted is not None:
                svgs[key] = extracted.read()

    print(f"Loaded {len(svgs)} raw Twemoji SVGs")

    raw_catalog.sort(key=lambda e: int(e.get("sort_order", 999999)))

    rows: list[str] = []
    packed_svgs: dict[str, bytes] = {}

    for entry in raw_catalog:
        cat_raw = entry.get("category", "")
        category = CATEGORY_MAP.get(cat_raw)
        if not category:
            continue

        unified = entry.get("unified", "").lower()
        if not unified:
            continue

        # Try exact key, then non-fe0f key, then non-qualified if available.
        candidates = [unified, strip_fe0f(unified)]
        non_qual = (entry.get("non_qualified") or "").lower()
        if non_qual:
            candidates.extend([non_qual, strip_fe0f(non_qual)])

        matched_key = next((c for c in candidates if c in svgs), None)
        if matched_key is None:
            continue

        glyph = unified_to_emoji(unified)
        keywords_set: list[str] = []
        for field in (entry.get("short_name"), entry.get("name")):
            if field:
                clean = field.replace("_", " ").replace("\t", " ").lower().strip()
                if clean and clean not in keywords_set:
                    keywords_set.append(clean)
        for sn in entry.get("short_names") or []:
            clean = sn.replace("_", " ").replace("\t", " ").lower().strip()
            if clean and clean not in keywords_set:
                keywords_set.append(clean)
        keywords = " ".join(keywords_set)

        rows.append(f"{glyph}\t{matched_key}\t{category}\t{keywords}")
        packed_svgs[matched_key] = svgs[matched_key]

    catalog_bytes = ("\n".join(rows) + "\n").encode("utf-8")
    catalog_path = OUT_DIR / "catalog.tsv.gz"
    with gzip.open(catalog_path, "wb", compresslevel=9) as f:
        f.write(catalog_bytes)

    blob = bytearray()
    for key in sorted(packed_svgs):
        key_b = key.encode("utf-8")
        svg_b = packed_svgs[key]
        blob.extend(struct.pack("<H", len(key_b)))
        blob.extend(key_b)
        blob.extend(struct.pack("<I", len(svg_b)))
        blob.extend(svg_b)

    bin_path = OUT_DIR / "twemoji.bin.gz"
    with gzip.open(bin_path, "wb", compresslevel=9) as f:
        f.write(blob)

    print(f"Wrote {len(rows)} catalog entries -> {catalog_path} ({catalog_path.stat().st_size:,} bytes)")
    print(f"Wrote {len(packed_svgs)} unique SVGs -> {bin_path} ({bin_path.stat().st_size:,} bytes)")


if __name__ == "__main__":
    main()
