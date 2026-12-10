#!/usr/bin/env python3
"""Launch the public OpenVR loader against a private PICO IPC fixture."""
from pathlib import Path
import json, os, socket, struct, subprocess, sys, tempfile, threading, time

def listener(path):
    s=socket.socket(socket.AF_UNIX)
    s.bind(str(path))
    s.listen()
    s.settimeout(8)
    return s

def read_exact(sock,size):
    data=bytearray()
    while len(data)<size:
        b=sock.recv(size-len(data))
        if not b:
            raise EOFError(f"partial frame: {len(data)}/{size}")
        data.extend(b)
    return data

client, runtime = (str(Path(x).resolve()) for x in sys.argv[1:])
with tempfile.TemporaryDirectory(prefix="pico-ovr-") as root:
    root=Path(root)
    d=root/".local/share/pico-connect-linux"
    d.mkdir(parents=True)
    ov=root/".config/openvr"
    ov.mkdir(parents=True)
    (ov/"openvrpaths.vrpath").write_text(json.dumps(
        {"runtime":[runtime],"config":[str(ov)],"log":[str(ov)],"version":1,"jsonid":"vrpathreg"}))
    manifest=root/"actions.json"
    manifest.write_text(json.dumps({
        "action_sets":[{"name":"/actions/main"}],
        "actions":[{"name":f"/actions/main/in/{name}","type":typ}
                   for name,typ in [("fire","boolean"),("move","vector2"),("grip_pose","pose")]],
        "default_bindings":[{"controller_type":"oculus_touch","binding_url":"bindings.json"}]}))
    (root/"bindings.json").write_text(json.dumps({"bindings":{"/actions/main":{
        "sources":[{"path":f"/user/hand/left/input/{source}","inputs":{slot:{"output":f"/actions/main/in/{target}"}}}
                   for source,slot,target in [("trigger","click","fire"),("joystick","position","move")]],
        "poses":[{"path":"/user/hand/left/pose/raw","output":"/actions/main/in/grip_pose"}]}}}))
    packet=bytearray(2536)
    struct.pack_into("<IIqI3f4f",packet,0,0x5049434f,10,12345678,1,0.125,0,0,0,0,0,1)
    struct.pack_into("<2fII",packet,72,0.064,90,480,480)
    struct.pack_into("<I",packet,108,1)  # Fixed AADT
    struct.pack_into("<I3f4f",packet,160,1,0.25,0,0,0,0,0,1)
    struct.pack_into("<I4f",packet,216,64,0.25,0,0.7,0)
    with listener(d/"native-openvr-tracking.sock") as tracking, listener(d/"native-openvr-frames.sock") as frames:
        def track():
            with tracking.accept()[0] as peer:
                try:
                    while True:
                        peer.sendall(packet)
                        time.sleep(0.01)
                except (BrokenPipeError, ConnectionResetError):
                    pass
        thread=threading.Thread(target=track,daemon=True);thread.start()
        env=os.environ|{"HOME":str(root),"XDG_CONFIG_HOME":str(root/".config"),"VR_OVERRIDE":runtime}
        process=subprocess.Popen([client,str(manifest)],env=env)
        try:
            with frames.accept()[0] as peer:
                peer.settimeout(2)
                magic,w,h,_,pts,cts,qx,qy,qz,qw,x,y,z,_=struct.unpack("<4sIIIqq7fI",read_exact(peer,64))
                assert (magic,w,h,pts)==(b"PNV1",320,320,12345678)
                assert cts>0 and (qx,qy,qz,qw,x,y,z)==(0,0,0,1,0.125,0,0)
                assert read_exact(peer,w*h*4)==bytes([255,0,0,255])*(w*h)
                assert read_exact(peer,w*h*4)==bytes([0,0,255,255])*(w*h)
                assert peer.recv(1)==b""
            assert process.wait(timeout=8)==0
        finally:
            if process.poll() is None:
                process.kill(); process.wait()
        thread.join(1)
    print("PNV1 pair payload and producer pose verified")
