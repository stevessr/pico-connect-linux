# PICO 4 Ultra render models

`left.bin` and `right.bin` contain the PICO Connect OpenVR PICO4S controller
meshes and RGB albedo textures. These third-party assets are not original
project artwork. See the repository NOTICE. No PICO software is needed at
runtime to view the controllers.

To regenerate from a local PICO Connect installation, install Pillow and run
`python tools/pack_controllers.py /path/to/openvr_driver/resources/rendermodels`.
Each file starts with a 512 × 512 RGB8 atlas. Each following triangle stores
one part ID (0–6: binding slots, 7: body), then three vertices of eight
little-endian floats (position XYZ, UV, normal XYZ).
