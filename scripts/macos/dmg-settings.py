# Settings for dmgbuild, which build-dmg.sh runs. dmgbuild provides `defines`.

app = defines["app"]  # noqa: F821
assets = defines["assets"]  # noqa: F821

format = "UDZO"
icon = f"{assets}/AppIcon.icns"
background = f"{assets}/background.png"

# No hide_extensions: it adds Finder information to Iris.app, which breaks its signature. Finder
# hides .app by itself.
files = [(app, "Iris.app")]
symlinks = {"Applications": "/Applications"}

# build-dmg.py draws the background for these positions and sizes.
window_rect = ((200, 120), (640, 400))
icon_size = 112
text_size = 13
icon_locations = {"Iris.app": (170, 215), "Applications": (470, 215)}
