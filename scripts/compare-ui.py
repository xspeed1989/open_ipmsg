#!/usr/bin/env python3
"""Compare real, equally sized UI captures. Requires Pillow (QA only)."""
import argparse
from pathlib import Path

from PIL import Image, ImageChops, ImageStat


def compare(old, new, roi=None):
    if old.size != new.size:
        raise ValueError(f"different dimensions: {old.size} vs {new.size}")
    if roi:
        x, y, right, bottom = roi
        if not (0 <= x < right <= old.width and 0 <= y < bottom <= old.height):
            raise ValueError(f"crop {roi} outside {old.size}")
        old, new = old.crop(roi), new.crop(roi)
    diff = ImageChops.difference(old, new)
    r, g, b = diff.split()
    delta = ImageChops.lighter(ImageChops.lighter(r, g), b)
    hist = delta.histogram()
    total = sum(hist)
    return old, new, delta, 100 * hist[0] / total, 100 * sum(hist[:17]) / total, sum(ImageStat.Stat(diff).mean) / 3


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('reference', type=Path)
    p.add_argument('candidate', type=Path)
    p.add_argument('--scene', help='compare only this PNG stem')
    p.add_argument('--crop', type=int, nargs=4, metavar=('LEFT', 'TOP', 'RIGHT', 'BOTTOM'))
    p.add_argument('--out', type=Path, help='write reference | candidate | max-channel difference ×8')
    p.add_argument('--min-within', type=float, default=0, help='fail if any scene falls below this %% within ±16')
    args = p.parse_args()
    if not 0 <= args.min_within <= 100:
        p.error('--min-within must be between 0 and 100')
    files = sorted(f for f in args.reference.glob('*.png') if not args.scene or f.stem == args.scene)
    if not files:
        p.error('no matching reference PNGs')
    if args.out:
        if args.out.resolve() in (args.reference.resolve(), args.candidate.resolve()):
            p.error('--out must not be an input directory')
        args.out.mkdir(exist_ok=True, parents=True)
    print('scene                 exact   within ±16    RGB MAE')
    ok = True
    for ref in files:
        try:
            with Image.open(ref) as a, Image.open(args.candidate / ref.name) as b:
                old, new, delta, exact, within, mae = compare(a.convert('RGB'), b.convert('RGB'), args.crop)
        except (OSError, ValueError) as e:
            p.exit(1, f'{ref.name}: {e}\n')
        print(f'{ref.stem:18} {exact:7.2f}% {within:10.2f}% {mae:10.3f}')
        ok &= within >= args.min_within
        if args.out:
            sheet = Image.new('RGB', (old.width * 3, old.height))
            for i, im in enumerate((old, new, delta.point([min(255, v * 8) for v in range(256)]))):
                sheet.paste(im, (i * old.width, 0))
            sheet.save(args.out / ref.name)
    return 0 if ok else 1


if __name__ == '__main__':
    raise SystemExit(main())
