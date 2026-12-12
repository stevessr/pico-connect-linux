"""Pack a local PICO Connect openvr_driver/resources/rendermodels directory.

Usage: python tools/pack_controllers.py /path/to/rendermodels
Requires Pillow. The resulting assets are embedded by cargo build.
"""
from pathlib import Path
import struct
import sys

from PIL import Image


def pack(root, side, buttons):
    directory = root / f"pico_4s_{side}controller"
    texture = Image.open(directory / "PICO4S_Controller_Albedo.png").convert("RGB")
    if texture.size != (512, 512):
        raise ValueError("Expected the PICO4S 512x512 albedo atlas")
    data = bytearray(texture.tobytes())
    # Slots follow CONTROLLER_BUTTON_MASKS; body has no binding.
    parts = [*buttons, "joystick", "trigger", "grip", "home_button", "app_button", "body"]
    for slot, part in enumerate(parts):
        tables = {"v": [], "vt": [], "vn": []}
        obj = directory / f"{side}_{part}.obj"
        for line in obj.read_text().splitlines():
            fields = line.split()
            if not fields:
                continue
            kind, *args = fields
            if kind in tables:
                tables[kind].append(tuple(map(float, args)))
            elif kind == "f":
                if len(args) != 3:
                    raise ValueError(f"Expected triangulated mesh in {obj}")
                data.append(slot)
                for corner in args:
                    v, uv, normal = [tables[k][int(i) - 1] for k, i in zip(tables, corner.split("/"))]
                    data.extend(struct.pack("<8f", *v, *uv, *normal))
    return data


if __name__ == "__main__":
    root = Path(sys.argv[1])
    out = Path(__file__).resolve().parents[1] / "src/gui/assets/pico4s"
    out.mkdir(exist_ok=True)
    for side, buttons in [("left", ("x_button", "y_button")), ("right", ("a_button", "b_button"))]:
        (out / f"{side}.bin").write_bytes(pack(root, side, buttons))
