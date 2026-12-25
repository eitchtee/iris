"""Draws the app icon and the disk image's background. build-dmg.sh runs it.

Usage: build-dmg.py <output directory>
"""

import sys
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter, ImageFont

# The app's colours, from crates/iris-app/src/ui.rs.
BACKGROUND = "#0D0F14"
TEXT = "#E6E9F0"
MUTED = "#98A1B5"
ACCENT = "#7C5CFC"
ACCENT_BRIGHT = "#957BFF"

WINDOW = (640, 400)
# Icon centres and size, as in dmg-settings.py.
SLOTS = ((170, 215), (470, 215))
ICON_SIZE = 112
# Finder draws the names in black or white, depending on the Mac's appearance. Both are readable
# on this.
LABEL = "#7B7896"


def glow(size, center, radius, inner, outer):
    """Fades from `inner` at the center to `outer` at the radius."""
    # Pillow's gradient reaches only 179 at the middle of each edge, and white in the corners.
    fade = Image.radial_gradient("L").point(lambda value: min(255, value * 255 // 179))
    fade = fade.resize((radius * 2, radius * 2), Image.Resampling.BICUBIC)
    mask = Image.new("L", size, 255)
    mask.paste(fade, (center[0] - radius, center[1] - radius))
    return Image.composite(Image.new("RGB", size, outer), Image.new("RGB", size, inner), mask)


def disc(size, radius):
    mask = Image.new("L", (size, size))
    middle = size // 2
    ImageDraw.Draw(mask).circle((middle, middle), radius, fill=255)
    return mask


def ring(size, outer, inner):
    return ImageChops.subtract(disc(size, outer), disc(size, inner))


def app_icon():
    # Twice the final size, for smooth edges.
    size = 2048
    middle = (size // 2, size // 2)

    art = glow((size, size), middle, 1100, "#161B28", BACKGROUND)
    halo = ring(size, 580, 340).filter(ImageFilter.GaussianBlur(110))
    art.paste(ACCENT, mask=halo.point(lambda value: value * 6 // 10))
    art.paste(glow((size, size), middle, 580, ACCENT_BRIGHT, ACCENT), mask=ring(size, 560, 450))
    art.paste(ACCENT_BRIGHT, mask=ring(size, 370, 310))
    pupil = disc(size, 190)
    art.paste(ACCENT_BRIGHT, mask=pupil.filter(ImageFilter.GaussianBlur(60)))
    art.paste("#F4F1FF", mask=pupil)

    # Apple's icon grid: an 824 px tile with 185 px corners on a 1024 px canvas.
    edges = (200, 200, size - 201, size - 201)
    # The rim keeps the tile visible on dark backgrounds, such as the disk image's.
    ImageDraw.Draw(art).rounded_rectangle(edges, 370, outline="#343C52", width=12)
    tile = Image.new("L", (size, size))
    ImageDraw.Draw(tile).rounded_rectangle(edges, 370, fill=255)
    art.putalpha(tile)
    return art.resize((1024, 1024), Image.Resampling.LANCZOS)


def background(scale):
    # Four times the final size, for smooth edges.
    unit = scale * 4
    size = (WINDOW[0] * unit, WINDOW[1] * unit)
    middle = WINDOW[0] // 2

    art = glow(size, (middle * unit, -40 * unit), 340 * unit, "#2C2358", BACKGROUND)
    draw = ImageDraw.Draw(art)
    # The font that comes with Pillow, so the result is the same on every computer.
    for text, y, points, color, weight in (
        ("Iris", 52, 34, TEXT, 0.5),
        ("Drag Iris to Applications", 88, 14, MUTED, 0),
    ):
        draw.text(
            (middle * unit, y * unit),
            text,
            fill=color,
            font=ImageFont.load_default(points * unit),
            anchor="mm",
            stroke_width=weight * unit,
        )

    y = SLOTS[0][1]
    arrow = [(middle - 9, y - 18), (middle + 9, y), (middle - 9, y + 18)]
    draw.line([(x * unit, y * unit) for x, y in arrow], ACCENT_BRIGHT, 5 * unit, joint="curve")
    for x, y in (arrow[0], arrow[-1]):
        draw.circle((x * unit, y * unit), 2.5 * unit, fill=ACCENT_BRIGHT)

    for x, y in SLOTS:
        top = y + ICON_SIZE // 2 + 3
        box = (x - 54, top, x + 54, top + 24)
        draw.rounded_rectangle([edge * unit for edge in box], 12 * unit, fill=LABEL)

    return art.resize((WINDOW[0] * scale, WINDOW[1] * scale), Image.Resampling.LANCZOS)


def main():
    out = Path(sys.argv[1])
    iconset = out / "AppIcon.iconset"
    iconset.mkdir(parents=True, exist_ok=True)

    icon = app_icon()
    for points in (16, 32, 128, 256, 512):
        for scale, suffix in ((1, ""), (2, "@2x")):
            pixels = points * scale
            image = icon.resize((pixels, pixels), Image.Resampling.LANCZOS)
            image.save(iconset / f"icon_{points}x{points}{suffix}.png")

    # dmgbuild finds the @2x file by its name, and joins the two.
    background(1).save(out / "background.png", dpi=(72, 72))
    background(2).save(out / "background@2x.png", dpi=(144, 144))


main()
