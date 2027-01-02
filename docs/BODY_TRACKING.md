# Full Body Tracking (FBT) — integration proposal

> **Status:** phases 1–2 are implemented on this branch — see [§6 Implementation status](#6-implementation-status).

Proposal to add Full Body Tracking support, based on how [ALVR](https://github.com/alvr-org/ALVR)
implements it. The goal: when the headset's body tracking is on, SteamVR sees up to **8 virtual
trackers** (chest, hips, left/right elbow, left/right knee, left/right foot), so full-body avatars
work in VRChat and other tracker-aware games.

The good news: **almost all the work is PC-side**. The headset (official PICO Connect app) already
computes and streams the body skeleton — `ps_rpc/streaming/body_tracking.proto` is already in
`proto/` and compiled by `build.rs`, and the event-type constants already exist in
`src/proto.rs` (`event_types::BODY_JOINT_LOCATIONS`, `event_types::CHANGE_BODY_TRACKING_STATE`,
lines 140–141). They are simply not consumed yet: `handle_vr_event_stream()` in `src/session.rs`
has no arm for them, so the events fall into the `other => trace!` bucket.

---

## 1. How ALVR does FBT (reference implementation)

ALVR's pipeline: **OpenXR client on the headset → network packet → server maps skeleton to 8
trackers → SteamVR driver shows 8 generic tracker devices.**

### 1.1 Headset side (ALVR's OpenXR client)

Two OpenXR extensions are supported, tried in order:

| Extension | Platform | Wrapper in ALVR |
|---|---|---|
| `XR_FB_body_tracking` | Meta/Quest | `alvr/client_openxr/src/extra_extensions/body_tracking_fb.rs` |
| `XR_BD_body_tracking` | PICO (ByteDance) | `alvr/client_openxr/src/extra_extensions/body_tracking_bd.rs` |

Tracker creation (`alvr/client_openxr/src/interaction.rs`, ~lines 577–648):

- FB: joint set `FULL_BODY_M` first, fallback to `DEFAULT` (upper body only).
- BD: joint set `FULL_BODY_JOINTS` (24 joints, high accuracy) first, fallback to
  `BODY_WITHOUT_ARM`; optional calibration prompt via `xrStartBodyTrackingCalibAppBD`
  (`CalibAppFlagBD::MOTION_TRACKER_2`). Fidelity is also requested via
  `XR_META_body_tracking_fidelity` when available.
- A third mode tracks external **PICO Motion Tracker 2** devices (up to 3) via
  `MotionTrackerBD` (`XR_BD_object_tracking`) — relevant later for adding Motion Tracker support
  to pico-connect-linux (ALVR commits `1e871648` #2674, `94d57115` #2712).

Per frame, `get_body_skeleton()` (`interaction.rs`, ~lines 1044–1105) locates body joints in
stage space and packs them into `BodySkeleton` (`alvr/common/src/primitives.rs`, lines 118–130):

```rust
pub struct BodySkeletonFb {
    pub upper_body: [Option<Pose>; 18],          // FB default set
    pub lower_body: Option<[Option<Pose>; 14]>,  // FB full-body legs
}
pub struct BodySkeletonBd(pub [Option<Pose>; 24]); // BD full body
pub enum BodySkeleton { Fb(Box<BodySkeletonFb>), Bd(Box<BodySkeletonBd>) }
```

The skeleton rides along in the `DevicePose` packet (`alvr/packets/src/lib.rs`, line 238:
`pub body: Option<BodySkeleton>`).

### 1.2 PC server side — skeleton → 8 trackers

`alvr/server_core/src/tracking/body.rs`, `extract_default_trackers()` (line 143). Joint indices
used (lines 11–26):

| Tracker | FB index | BD index |
|---|---|---|
| chest | `CHEST_FB = 5` (upper_body) | `SPINE3_BD = 9` |
| hips | `HIPS_FB = 1` (upper_body) | `PELVIS_BD = 0` |
| left elbow | `LEFT_ARM_LOWER = 11` | `LEFT_ELBOW_BD = 18` |
| right elbow | `RIGHT_ARM_LOWER = 16` | `RIGHT_ELBOW_BD = 19` |
| left knee | lower_body `LEFT_LOWER_LEG = 1` | `LEFT_KNEE_BD = 4` |
| right knee | lower_body `RIGHT_LOWER_LEG = 8` | `RIGHT_KNEE_BD = 5` |
| left foot | lower_body `LEFT_FOOT_BALL = 6` | `LEFT_FOOT_BD = 10` |
| right foot | lower_body `RIGHT_FOOT_BALL = 13` | `RIGHT_FOOT_BD = 11` |

Result: 8 `(tracker_id, DeviceMotion)` pairs (velocities left zero — SteamVR extrapolates).
Tracker order/ids are fixed in `alvr/server_openvr/src/tracking.rs` (`BODY_TRACKER_IDS`,
`LazyLock<[u64; 8]>`). There is also an optional **OSC sink** for VRChat that streams the same 8
trackers to `/tracking/trackers/N/` (positions only) — a possible later addition.

### 1.3 SteamVR driver side — 8 fake Vive trackers

`alvr/server_openvr/cpp/alvr_server/FakeViveTracker.h/.cpp`:

- Each tracker is a `TrackedDevice` with `TrackedDeviceClass_GenericTracker`.
- Properties: tracking system `"ALVRTrackerCustom"`, model number `"Vive Tracker Pro MV"`,
  render model `"{htc}vr_tracker_vive_1_0"`, and a role string in
  `Prop_RegisteredDeviceType_String`: `"ALVR/tracker/chest"`, `".../waist"`,
  `".../left_foot"`, `".../right_foot"`, `".../left_knee"`, `".../right_knee"`,
  `".../left_elbow"`, `".../right_elbow"` (lines 115–134). VRChat reads this string to map
  trackers onto avatar bones.
- `OnPoseUpdated(timestamp, motion)`: a null motion marks the tracker inactive (device disabled),
  which is how "body tracking paused/lost" is signalled (fix in ALVR #2413).
- Devices are created in `alvr_server.cpp` (~lines 289–350) when the `FakeViveTracker` sink is
  enabled; leg trackers only when `m_bodyTrackingHasLegs` is set (i.e. the full-body set is
  actually available).

### 1.4 Settings

`alvr/session/src/settings.rs` (`BodyTrackingConfig` at line 978, defaults ~lines 2030–2046):
per-source options
(`prefer_full_body`, `prefer_high_fidelity`, BD `high_accuracy`, `prompt_calibration_on_start`)
and a sink choice (`FakeViveTracker` vs VRChat OSC). GUI toggles feed these; the driver gets the
two booleans over FFI (`m_enableBodyTrackingFakeVive`, `m_bodyTrackingHasLegs`).

Original FBT commit for reference: ALVR `c1ee1cf2` "meta quest full body tracking (#1979)".

---

## 2. What pico-connect-linux already has

- `proto/ps_rpc/streaming/body_tracking.proto` (compiled via `build.rs`):
  - `ChangeBodyTrackingStateEvent { enable_flag, body_joint_set, bone_length, alg_mode }`
  - `BodyJointLocationsEvent { timestamp_ns, is_active, joint_locations[], joint_velocities[],
    joint_accelerations[], posture_flags[], global_pose[] }`
  - `UpdateBodyTrackingStateEvent` (api_version, tracking_mode, state/status/error codes) and
    `UpdateBodyTrackerStateEvent` (calibrate_flag, motion_tracker_mode, connected_tracker_id/sn)
    — the latter two look like headset→PC status pushes, useful for logging and later features.
- `event_types::BODY_JOINT_LOCATIONS` / `CHANGE_BODY_TRACKING_STATE` constants in `src/proto.rs`.
- The established pattern for every other tracking feature:
  - enable: `send_*_tracking_state()` in `src/session.rs` sends a `Change*Event` on the **Switch
    channel** (`send_switch_notify`), verified against the official app;
  - data: `handle_vr_event_stream()` dispatches `*JointLocationsEvent` to
    `VrTrackingHub::on_*` in `src/vr/session.rs`, which updates `VrTrackingState` and calls
    `bridge_notify.notify_one()`;
  - bridge: the writer task packs `VrTrackingState` into `BridgeTrackingPacket` (v10, 2016 bytes,
    `src/vr/steamvr_bridge.rs`);
  - driver: `BridgeLoop()` in `steamvr-driver/driver_pico_linux.cpp` reads fixed-size packets and
    dispatches to per-device classes (`PicoHmdDevice`, `PicoControllerDevice`, `PicoHandDevice`);
    hands are registered lazily from `RunFrame()` via `TrackedDeviceAdded`.
- `ps_rpc.Pose { orientation: Quaternion, position: Vector }` is the same type already used for
  device/hand poses, so `BodyJointLocation.pose` needs no new conversion code.

---

## 3. Proposed design

### 3.1 Rust: receive body joints and compute the 8 virtual trackers

1. **Event dispatch** — add an arm in `handle_vr_event_stream()` (`src/session.rs`, ~4096):
   `BODY_JOINT_LOCATIONS => vr_hub.on_body_tracking(&ev)`.

2. **Hub state** — in `src/vr/session.rs`, mirror the hand-tracking pattern:
   - `BodyTrackerSnapshot { active: bool, pos: [f32; 3], rot: [f32; 4] }` (8 of them, in the
     ALVR order: chest, hips, L/R elbow, L/R knee, L/R foot).
   - `VrTrackingHub::on_body_tracking(&self, ev: &BodyJointLocationsEvent)`: read
     `ev.joint_locations`, apply the BD joint-index table from §1.2 (single place to fix the
     mapping if the wire order differs — see §4), fill the 8 snapshots, honour `ev.is_active`
     and per-joint `location_flags`, then `bridge_notify.notify_one()` + `broadcast_ipc()`.
   - Add `expire_if_stale` handling in `snapshot()` like the hands do, so a stopped body stream
     marks trackers inactive.
   - Doing the skeleton→trackers mapping in Rust (not C++) keeps the driver thin and matches
     ALVR's split: all skeleton knowledge lives on one side.

3. **Enable toggle** — `send_body_tracking_state(enable)` sending
   `ChangeBodyTrackingStateEvent` on the Switch channel, exactly like `send_hand_tracking_state()`.
   Add `enable_body_tracking: bool` to `ServerConfig` (`src/session.rs:112`) and a toggle on the
   tracking page (`src/gui/pages/tracking.rs`, next to face/eye/hand switches). Gate it through
   `Features` (`src/headset.rs:88`) per headset model, like `face_tracking`/`eye_tracking`.
   `body_joint_set` / `alg_mode` / `bone_length` values: start with the full-body set and
   defaults, verify against what the official PICO Connect app sends (§4).

### 3.2 Bridge: `BridgeTrackingPacket` v11

Extend the packet with the 8 trackers instead of adding a new packet type — `BridgeLoop()` reads
one fixed-size record at a time, so a second record type would need framing:

```rust
// src/vr/steamvr_bridge.rs
#[repr(C)]
struct BridgeBodyTrackerData {
    active: u32,
    pos: [f32; 3],
    rot: [f32; 4], // x, y, z, w
} // 32 bytes

// inside BridgeTrackingPacket, after gaze_dir:
body_tracker_count: u32,          // 8
body_trackers: [BridgeBodyTrackerData; 8], // +256 bytes
```

- Bump `BRIDGE_VERSION` 10 → 11 (line 29); new size 2272 bytes — update the `#[repr(C)]` size
  assert (~line 230), the C++ `static_assert` (`driver_pico_linux.cpp:155`) and the ABI test
  `bridge_abi_struct_sizes_match_cpp` (~lines 727–733).
- The version check in `BridgeLoop()` (`pkt.version != kBridgeVersion`) already guards old/new
  mismatches.

### 3.3 C++ driver: `PicoBodyTrackerDevice`

Model it on this repo's `PicoHandDevice` (lazy registration) and ALVR's `FakeViveTracker`:

- New class implementing `vr::ITrackedDeviceServerDriver`, `TrackedDeviceClass_GenericTracker`;
  properties: tracking system name, model number, render model `{htc}vr_tracker_vive_1_0`, and
  `Prop_RegisteredDeviceType_String` = `"pico/tracker/chest"`, `"pico/tracker/waist"`,
  `"pico/tracker/left_elbow"`, … (role strings VRChat uses).
- In `PicoServerDriverProvider::Init`, create 8 devices but register them lazily in `RunFrame()`
  when the first live body pose arrives (`body_tracker_count > 0` and at least one `active`),
  same pattern as `want_left_hand_add_` / `TrackedDeviceAdded`.
- `UpdateFromBridge`-style method fills a `DriverPose_t` from each `BridgeBodyTrackerData` and
  calls `TrackedDevicePoseUpdated`; `active == 0` → device not tracking (SteamVR shows it
  disconnected), mirroring ALVR's null-motion handling.
- No velocities needed initially (ALVR sends zeros too); SteamVR extrapolates.

### 3.4 GUI

- Toggle "Body tracking" on the tracking page + `enable_body_tracking` in settings
  (persisted like the other toggles).
- Optionally surface `UpdateBodyTrackingStateEvent` status (tracking_mode / error codes) in the
  GUI log or status line — helpful for calibration/accuracy debugging.

---

## 4. Open questions to verify during implementation

1. **Joint order on the wire.** `BodyJointLocationsEvent.joint_locations` is positional and the
   proto has no joint enum. It very likely follows the PICO/BD body joint order (same 24-joint
   skeleton as `XR_BD_body_tracking`), but this should be confirmed empirically (log joint
   positions and check which index moves with the knee/foot/elbow, or compare against the
   official PICO Connect app). ALVR's BD indices (§1.2) are the starting table.
2. **`body_joint_set` / `alg_mode` wire values** that the official app sends for
   `ChangeBodyTrackingStateEvent` (full-body vs without-arms; algorithm mode). Try the obvious
   enum values first; the headset's reaction (does it start streaming?) tells us.
3. **Do events flow without an explicit enable?** Hand/face/eye tracking need a
   `Change*StateEvent` on the Switch channel first; body tracking probably behaves the same, but
   it's worth checking whether `BodyJointLocationsEvent` arrives on its own.
4. **Coordinate space.** `joint_locations[].pose` vs `global_pose[]`: which one is already in the
   same tracking space as `DevicePoseEvent` (the hub's existing convention)? Likely
   `joint_locations` (like hands), with `global_pose` as an alternative world-space variant —
   verify with a simple "raise your right hand above your head" test.
5. **`is_active` / `location_flags` / `posture_flags` semantics** for marking trackers stale or
   invalid (e.g. occluded legs when sitting).

---

## 5. Suggested phases

1. **Core FBT**: parse `BodyJointLocationsEvent` → 8 tracker snapshots → bridge v11 → 8
   `PicoBodyTrackerDevice`s in SteamVR. Test with VRChat full-body avatar.
2. **GUI + settings**: `enable_body_tracking` toggle, Switch-channel enable event, `Features`
   gating per headset model, stale/expiry handling.
3. **Extras (later)**: PICO Motion Tracker 2 support (via `UpdateBodyTrackerStateEvent` /
   object tracking, ALVR #2674 & #2712), VRChat OSC sink (ALVR's alternative sink), body
   tracking fidelity option.

---

## 6. Implementation status

Phases 1–2 above are implemented (this branch):

- **Rust** (`src/vr/session.rs`): `BodyJointLocationsEvent` → `BodyTrackerSnapshot` ×8 using the
  BD joint table `[chest=SPINE3, waist=PELVIS, L/R elbow, L/R knee, L/R foot]`, with the same
  validity rule as the hands (`location_flags & 0x3` when flags are present, otherwise non-zero
  position) and the same 500 ms staleness expiry. `set_body_tracking_active(false)` clears them.
- **Bridge** (`src/vr/steamvr_bridge.rs`): `BridgeTrackingPacket` v11 = 2272 bytes with a new
  `BridgeBodyTrackerData[8]` (32 bytes: `active`, `pos[3]`, `rot[4]`); ABI asserts updated on
  both sides.
- **Server** (`src/session.rs`): `BODY_JOINT_LOCATIONS` event arm; `enable_body_tracking` config
  + `TrackingControlCmd::SetBodyTracking`; `ChangeBodyTrackingStateEvent { enable_flag,
  body_joint_set: 1 (full body), bone_length: None (headset's own), alg_mode: 0 }` sent on the
  Switch channel when toggled and at `START_STEAMVR_STREAMING`; `Features.body_tracking` gates it
  (on for the Modern/PICO Connect 20.x protocol).
- **Driver** (`steamvr-driver/driver_pico_linux.cpp`): `PicoBodyTrackerDevice` ×8 —
  `GenericTracker` with Vive-Tracker properties/icons and the Vive tracker input profile
  (same dressing as ALVR's FakeViveTracker), `DeviceHasNoIMU` so SteamVR does not extrapolate,
  registered lazily on the first live skeleton sample (like the hands), with memcmp de-dup.
- **GUI**: "Full body tracking / 全身追踪" switch on the Tracking page (persisted in `gui.json`),
  off by default — it needs open space in front of the headset and a calibration pass there.

Still to verify on hardware (open questions §4): wire joint order, `body_joint_set`/`alg_mode`
values, whether events arrive without the explicit enable, coordinate space
(`joint_locations` assumed, like the hands), and flag semantics when legs are occluded.

---

## Appendix: ALVR file map

| Concern | File |
|---|---|
| BD body tracker wrapper | `alvr/client_openxr/src/extra_extensions/body_tracking_bd.rs` |
| FB body tracker wrapper | `alvr/client_openxr/src/extra_extensions/body_tracking_fb.rs` |
| Tracker creation / skeleton readout | `alvr/client_openxr/src/interaction.rs` (~577–648, ~1044–1138) |
| Skeleton wire format | `alvr/common/src/primitives.rs` (118–130) |
| DevicePose packet carries skeleton | `alvr/packets/src/lib.rs` (238) |
| Skeleton → 8 trackers | `alvr/server_core/src/tracking/body.rs` (143) |
| Tracker ids | `alvr/server_openvr/src/tracking.rs` |
| Fake tracker SteamVR device | `alvr/server_openvr/cpp/alvr_server/FakeViveTracker.h/.cpp` |
| Device creation / pose dispatch | `alvr/server_openvr/cpp/alvr_server/alvr_server.cpp` (~289–350, ~413–430) |
| Settings | `alvr/session/src/settings.rs` (~2030–2046) |

Key ALVR commits: `c1ee1cf2` (FBT, #1979), `5b2ac30a` (pause at runtime, #1984),
`1e871648` (Pico Motion Trackers body, #2674), `94d57115` (object tracking, #2712),
`222ae539` (high fidelity IOBT, #2917).