// Fake two Intel adapters behind the dispatcher. No GPU or driver is required.
#include "../src/media/native_probe.cpp"
#include <cassert>
#include <cstdio>
#include <string>

namespace {
int made_configs, released_loaders, closed_sessions, queried, attempts;
mfxU32 node, selected;
bool unsupported, bind_fails, no_codecs;
mfxLoader loader_id = reinterpret_cast<mfxLoader>(1);
mfxConfig config_id = reinterpret_cast<mfxConfig>(2);
mfxSession session_id = reinterpret_cast<mfxSession>(3);
VADisplay display_id = reinterpret_cast<VADisplay>(4);
}

extern "C" mfxLoader MFX_CDECL MFXLoad() { made_configs = 0; node = 0; return loader_id; }
extern "C" void MFX_CDECL MFXUnload(mfxLoader loader) {
    assert(loader == loader_id);
    ++released_loaders;
}
extern "C" mfxConfig MFX_CDECL MFXCreateConfig(mfxLoader loader) {
    assert(loader == loader_id);
    ++made_configs;
    return config_id;
}
extern "C" mfxStatus MFX_CDECL MFXSetConfigFilterProperty(
        mfxConfig cfg, const mfxU8 *name, mfxVariant v) {
    assert(cfg == config_id && v.Type == MFX_VARIANT_TYPE_U32 && v.Version.Version == MFX_VARIANT_VERSION);
    const std::string key(reinterpret_cast<const char *>(name));
    if (key == "mfxImplDescription.Impl") assert(v.Data.U32 == MFX_IMPL_TYPE_HARDWARE);
    else if (key == "mfxImplDescription.AccelerationMode") assert(v.Data.U32 == MFX_ACCEL_MODE_VIA_VAAPI);
    else if (key == "mfxImplDescription.ApiVersion.Version") {
        mfxVersion version{};
        version.Version = v.Data.U32;
        assert(version.Major == 2 && version.Minor == 0);
    } else {
        assert(key == "mfxExtendedDeviceId.DRMRenderNodeNum");
        if (unsupported) return MFX_ERR_UNSUPPORTED;
        node = v.Data.U32;
    }
    return MFX_ERR_NONE;
}
extern "C" mfxStatus MFX_CDECL MFXCreateSession(mfxLoader loader, mfxU32 idx, mfxSession *s) {
    assert(loader == loader_id && idx == 0 && made_configs == 4);
    ++attempts;
    if (node != 128 && node != 129) return MFX_ERR_NOT_FOUND;
    selected = node;
    *s = session_id;
    return MFX_ERR_NONE;
}
extern "C" mfxStatus MFX_CDECL MFXClose(mfxSession session) {
    assert(session == session_id);
    ++closed_sessions;
    return MFX_ERR_NONE;
}
extern "C" mfxStatus MFX_CDECL MFXVideoCORE_SetHandle(mfxSession session, mfxHandleType type, mfxHDL display) {
    assert(session == session_id && type == MFX_HANDLE_VA_DISPLAY && display == display_id);
    return bind_fails ? MFX_ERR_DEVICE_FAILED : MFX_ERR_NONE;
}
extern "C" mfxStatus MFX_CDECL MFXVideoENCODE_Query(
        mfxSession session, mfxVideoParam *in, mfxVideoParam *out) {
    assert(session == session_id);
    ++queried;
    if (no_codecs || (selected == 128 && in->mfx.CodecId != MFX_CODEC_AVC)
            || (selected == 129 && in->mfx.CodecId == MFX_CODEC_AVC)) return MFX_ERR_UNSUPPORTED;
    *out = *in;
    return MFX_ERR_NONE;
}

int main() {
    const Library mock(nullptr); // find the exported mock functions in this executable
    constexpr uint32_t caps = AVC | HEVC | MAIN10 | AV1;
    assert(qsv_modern(mock, display_id, 128, caps) == AVC);
    assert(qsv_modern(mock, display_id, 129, caps) == (HEVC | MAIN10 | AV1));
    assert(qsv_modern(mock, display_id, 130, caps) == std::nullopt);
    assert(queried == 8);
    no_codecs = true;
    assert(qsv_modern(mock, display_id, 128, caps) == 0); // authoritative negative
    assert(queried == 12);
    bind_fails = true;
    assert(qsv_modern(mock, display_id, 129, caps) == 0); // no fallback to another adapter
    assert(queried == 12);
    unsupported = true;
    assert(qsv_modern(mock, display_id, 128, caps) == std::nullopt);
    assert(attempts == 5 && closed_sessions == 4 && released_loaders == 6);
    std::puts("oneVPL probe: 6 dispatcher cases passed");
}
