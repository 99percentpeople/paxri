"""Package the filled paths in assets/paxri.svg for desktop and Android builds."""
from pathlib import Path
import struct
import subprocess
import tempfile
import xml.etree.ElementTree as ET


ROOT = Path(__file__).resolve().parents[1]
SVG = ROOT / "assets/paxri.svg"
RES = ROOT / "mobile/android/res"


def light_logo():
    # Use the same curves with less padding once the launcher tile is gone.
    _, mark, prompt = ET.parse(SVG).getroot()
    (ROOT / "assets/paxri-light.svg").write_text(f"""<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="5 4 54 54">
  <path d="{mark.attrib['d']}" fill="#171717"/>
  <path d="{prompt.attrib['d']}" fill="#008573"/>
</svg>
""")


def desktop():
    with tempfile.TemporaryDirectory() as tmp:
        images = []
        for size in (16, 20, 24, 32, 40, 48, 64, 128, 256):
            image = Path(tmp) / f"{size}.png"
            subprocess.run(["rsvg-convert", "-w", str(size), "-o", image, SVG], check=True)
            images.append(image)
        subprocess.run(["convert", *images, SVG.with_suffix(".ico")], check=True)

    # Each modern ICNS record contains one PNG. Leave space around the macOS tile.
    def record(kind, data):
        return struct.pack(">4sI", kind, len(data) + 8) + data

    icons = []
    for size, kind in [(16, b"icp4"), (32, b"icp5"), (64, b"icp6"), (128, b"ic07"),
                       (256, b"ic08"), (512, b"ic09"), (1024, b"ic10")]:
        pad = round(size * 0.09)
        png = subprocess.check_output([
            "rsvg-convert", "--page-width", str(size), "--page-height", str(size),
            "--left", str(pad), "--top", str(pad), "-w", str(size - 2 * pad), SVG,
        ])
        icons.append(record(kind, png))
    SVG.with_suffix(".icns").write_bytes(record(b"icns", b"".join(icons)))


def android():
    background, *paths = ET.parse(SVG).getroot()
    (RES / "values/colors.xml").write_text(f"""<resources>
    <color name="paxri_background">{background.attrib['fill']}</color>
</resources>
""")
    # The splash uses a larger viewport to keep the unboxed mark compact.
    for name, size, viewport, fills in [
        ("foreground", 108, 108, [path.attrib["fill"] for path in paths]),
        ("notification", 24, 64, ["#FFFFFF"] * len(paths)),
        ("launch", 96, 192, ["@color/launch_mark", "@color/launch_prompt"]),
    ]:
        layers = []
        for path, fill in zip(paths, fills, strict=True):
            layers.append(f'        <path android:pathData="{path.attrib["d"]}" android:fillColor="{fill}"/>')
        foreground = "\n".join(layers)
        offset = (viewport - 64) // 2
        (RES / f"drawable/paxri_{name}.xml").write_text(f"""<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="{size}dp" android:height="{size}dp"
    android:viewportWidth="{viewport}" android:viewportHeight="{viewport}">
    <group android:translateX="{offset}" android:translateY="{offset}">
{foreground}
    </group>
</vector>
""")


if __name__ == "__main__":
    light_logo()
    desktop()
    android()
