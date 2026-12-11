// Experimental OpenVR client runtime. No OpenXR translation or SteamVR driver loading.
#include "readback.h"
#ifdef PICO_NATIVE_GPU_BUILD
#include "gpu_encode.h"
#include "../steamvr-driver/encoded_socket_write.h"
#endif
#include <ivrclientcore.h>
#include <array>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <filesystem>
#include <fstream>
#include <nlohmann/json.hpp>
#include <unordered_map>
#include <optional>
#include <poll.h>
#include <string>
#include <thread>
#include <type_traits>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

namespace pico_openvr {
using namespace vr;
using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;
#include "abi_tags.inc"

struct Controller {
    uint32_t active;
    float xyz[3], quat[4], velocity[3], angular[3];
    uint32_t buttons;
    float joy_x, joy_y, trigger, grip;
};
struct Tracking {
    uint32_t magic, version;
    int64_t timestamp;
    uint32_t active;
    float xyz[3], quat[4], velocity[3], angular[3];
    float ipd, refresh;
    uint32_t width, height;
    uint32_t config[6];
    float gaze[4], fov[2][4];
    Controller hands[2];
};
static_assert(offsetof(Tracking,hands) == 160 && sizeof(Tracking) == 312);
constexpr size_t tracking_bytes = 2536;
struct Header {
    char magic[4]{'P','N','V','1'};
    uint32_t width{}, height{}, reserved{};
    int64_t pose_ns{}, capture_ns{};
    float quat[4]{}, xyz[3]{};
    uint32_t tail{};
};
static_assert(sizeof(Header) == 64 && offsetof(Header,xyz) == 48);
struct Frame { Header header; std::array<std::vector<uint8_t>,2> eyes; };

std::string socket_path(const char *name) {
    const char *home = std::getenv("HOME");
    if (!home || !*home) return {};
    return std::string(home) + "/.local/share/pico-connect-linux/native-openvr-" + name + ".sock";
}

int connect_local(const char *name) {
    auto path = socket_path(name);
    sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    if (path.empty() || path.size() >= sizeof(addr.sun_path)) return -1;
    std::memcpy(addr.sun_path,path.c_str(),path.size()+1);
    int fd = socket(AF_UNIX,SOCK_STREAM|SOCK_CLOEXEC|SOCK_NONBLOCK,0);
    if (fd < 0) return -1;
    ucred cred{};
    socklen_t cred_size = sizeof(cred);
    if (connect(fd,reinterpret_cast<sockaddr*>(&addr),sizeof(addr)) ||
        getsockopt(fd,SOL_SOCKET,SO_PEERCRED,&cred,&cred_size) || cred.uid != geteuid()) {
        close(fd); return -1;
    }
    return fd;
}

bool transfer(int fd, void *ptr, size_t n, bool write, Clock::time_point deadline) {
    auto *p = static_cast<uint8_t*>(ptr);
    while (n) {
        const auto left = std::chrono::ceil<std::chrono::milliseconds>(deadline-Clock::now()).count();
        if (left <= 0) return false;
        pollfd f{fd,short(write?POLLOUT:POLLIN),0};
        if (poll(&f,1,int(left)) <= 0) return false;
        const ssize_t done = write ? send(fd,p,n,MSG_NOSIGNAL) : recv(fd,p,n,0);
        if (done < 0 && (errno == EAGAIN || errno == EINTR)) continue;
        if (done <= 0) return false;
        p += done; n -= size_t(done);
    }
    return true;
}

bool gpu_requested() {
    const auto *value=std::getenv("PICO_NATIVE_GPU");
    return value&&!std::strcmp(value,"1");
}
#ifdef PICO_NATIVE_GPU_BUILD
struct EncodedHeader {
    uint32_t magic{0x50454e43},eye{},index{},codec{},width{},height{},len{},flags{};
    float quat[4]{},xyz[3]{},gaze[2]{0.5f,0.5f};
    uint32_t pad{};
    int64_t pose_ns{},capture_ns{},start_ms{},finish_ms{};
};
static_assert(sizeof(EncodedHeader)==104 && offsetof(EncodedHeader,pose_ns)==72);
int64_t realtime_ns() {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(
        std::chrono::system_clock::now().time_since_epoch()).count();
}
struct GpuStreamer {
    GpuOwner owner;
    int socket{-1};
    uint32_t index{1},idr_sequence{};
    bool force_idr{true};
    Clock::time_point retry{};
    uint64_t frames{},drops{};
    int64_t capture_ns{};
    uint64_t capture_pair_us{}, capture_us_total{}, encode_send_us_total{};
    ~GpuStreamer(){close_socket();}
    void close_socket(){if(socket>=0)::close(socket);socket=-1;force_idr=true;}
    void stop(){
        if(frames||drops)std::fprintf(stderr,"pico-native-openvr GPU: frames=%llu drops=%llu capture_avg_us=%llu encode_send_avg_us=%llu cache_hits=%llu cache_misses=%llu\n",
            (unsigned long long)frames,(unsigned long long)drops,
            (unsigned long long)(frames?capture_us_total/frames:0),(unsigned long long)(frames?encode_send_us_total/frames:0),
            (unsigned long long)owner.cache_hits,(unsigned long long)owner.cache_misses);
        close_socket();owner.reset();owner.cache_hits=owner.cache_misses=0;
        index=1;frames=drops=capture_us_total=encode_send_us_total=0;retry={};
    }
    bool prepare(const Tracking &p,const vr::VRVulkanTextureData_t &texture,GpuShape shape){
        if(!shape.valid()||!texture.m_pPhysicalDevice)return false;
        const auto uuid=device_uuid(texture.m_pPhysicalDevice);
        const uint32_t rate=std::clamp(p.config[3],100u,600000u);
        if(!owner.encoder.IsReady()||owner.shape!=shape||owner.uuid!=uuid){
            if(Clock::now()<retry)return false;
            close_socket();
            std::string error;
            if(!owner.init(uuid,shape,rate,error)){
                std::fprintf(stderr,"pico-native-openvr GPU initialization failed: %s\n",error.c_str());
                retry=Clock::now()+3s;
                return false;
            }
            std::fprintf(stderr,"pico-native-openvr GPU: Vulkan NV12 -> CUDA OPAQUE_FD -> NVENC (%ux%u %u Hz)\n",shape.w,shape.h,shape.hz);
        }
        if(owner.encoder.BitrateKbps()!=rate && !owner.encoder.ReconfigureBitrate(rate)){
            close_socket();owner.reset();retry=Clock::now()+1s;return false;
        }
        return true;
    }
    bool connected(){
        if(socket>=0)return true;
        socket=connect_local("encoded");
        force_idr=true;
        return socket>=0;
    }
    bool submit_pair(const Tracking &p) {
        if(!owner.encoder.WaitStereoTimeline(0,owner.sequence)){close_socket();owner.reset();return false;}
        const auto start=Clock::now();
        const auto begin=realtime_ns()/1'000'000;
        const bool idr=force_idr||idr_sequence!=p.config[4];
        bool sent=false;
        const auto shape=owner.shape;
        bool encoded=owner.encoder.WithStereoBitstreams(idr,0,[&](auto left,auto right){
            if(!left.size||!right.size||left.size>16*1024*1024||right.size>16*1024*1024)return;
            const decltype(left) views[]{left,right};
            EncodedHeader headers[2];
            iovec iov[4];
            const auto finish=realtime_ns()/1'000'000;
            for(uint32_t eye=0;eye<2;++eye){
                auto &hdr=headers[eye];const auto &nal=views[eye];
                hdr.eye=eye;hdr.index=index;hdr.codec=shape.codec;hdr.width=shape.w;hdr.height=shape.h;
                hdr.len=uint32_t(nal.size);hdr.flags=nal.idr?1u:0u;
                std::copy_n(p.quat,4,hdr.quat);std::copy_n(p.xyz,3,hdr.xyz);
                hdr.pose_ns=p.timestamp;hdr.capture_ns=capture_ns;hdr.start_ms=begin;hdr.finish_ms=finish;
                iov[2*eye]={&hdr,sizeof(hdr)};
                iov[2*eye+1]={const_cast<uint8_t*>(nal.data),nal.size};
            }
            sent=pico_nv12::SendVectors(socket,iov,4,8);
        });
        if(!encoded || !owner.encoder.SignalStereoTimeline(0,owner.sequence+1)){
            close_socket();owner.reset();retry=Clock::now()+1s;++drops;return false;
        }
        ++owner.sequence;
        if(++index==0)index=1;
        if(!sent){close_socket();++drops;return true;}
        ++frames;force_idr=false;idr_sequence=p.config[4];
        capture_us_total+=capture_pair_us;
        encode_send_us_total+=std::chrono::duration_cast<std::chrono::microseconds>(Clock::now()-start).count();
        if(frames==1 || frames%300==0)std::fprintf(stderr,"pico-native-openvr GPU: frames=%llu drops=%llu capture_avg_us=%llu encode_send_avg_us=%llu cache_hits=%llu cache_misses=%llu\n",
            (unsigned long long)frames,(unsigned long long)drops,
            (unsigned long long)(capture_us_total/frames),(unsigned long long)(encode_send_us_total/frames),
            (unsigned long long)owner.cache_hits,(unsigned long long)owner.cache_misses);
        return true;
    }
};
#endif

struct Runtime {
    std::mutex lifecycle, pose_lock, frame_lock, pending_lock;
    std::condition_variable pending_ready;
    std::jthread tracker, sender;
    Tracking pose{}, rendered{};
    Clock::time_point last_packet{}, next_frame{};
    std::atomic<ETrackingUniverseOrigin> origin{TrackingUniverseStanding};
    Frame building;
    std::optional<Frame> pending;
    uint32_t submitted{};
    std::atomic<bool> active{};
    std::atomic<bool> suspended{};
    std::atomic<uint64_t> sent{}, dropped{};
#ifdef PICO_NATIVE_GPU_BUILD
    GpuStreamer gpu;
#endif

    Tracking latest() {
        std::lock_guard lock(pose_lock);
        if (Clock::now()-last_packet > 250ms) return {};
        return pose;
    }
    void publish(Frame &&frame) {
        std::lock_guard lock(pending_lock);
        if (pending) ++dropped;
        pending = std::move(frame);
        pending_ready.notify_one();
    }
    void start() {
        std::lock_guard lock(lifecycle);
        if (active) return;
        tracker = std::jthread([this](std::stop_token stop) {
            std::array<uint8_t,tracking_bytes> data{};
            while (!stop.stop_requested()) {
                int fd = connect_local("tracking");
                if (fd < 0) { std::this_thread::sleep_for(50ms); continue; }
                while (!stop.stop_requested() && transfer(fd,data.data(),data.size(),false,Clock::now()+200ms)) {
                    Tracking pkt{};
                    std::memcpy(&pkt,data.data(),sizeof(pkt));
                    if (pkt.magic != 0x5049434f || pkt.version != 10) break;
                    std::lock_guard lock(pose_lock);
                    pose = pkt; last_packet = Clock::now();
                }
                close(fd);
                std::lock_guard lock(pose_lock);
                pose = {}; last_packet = {};
            }
        });
        sender = std::jthread([this](std::stop_token stop) {
            while (!stop.stop_requested()) {
                Frame frame;
                {
                    std::unique_lock lock(pending_lock);
                    pending_ready.wait_for(lock,50ms,[&]{ return pending.has_value() || stop.stop_requested(); });
                    if (stop.stop_requested() || !pending) continue;
                    frame = std::move(*pending); pending.reset();
                }
                const int fd = connect_local("frames");
                if (fd < 0) { ++dropped; continue; }
                const auto deadline = Clock::now()+100ms;
                const bool ok = transfer(fd,&frame.header,sizeof(Header),true,deadline)
                    && transfer(fd,frame.eyes[0].data(),frame.eyes[0].size(),true,deadline)
                    && transfer(fd,frame.eyes[1].data(),frame.eyes[1].size(),true,deadline);
                close(fd);
                if (ok) ++sent; else ++dropped;
            }
        });
        active = true;
    }
    void stop() {
        std::lock_guard lock(lifecycle);
        active = false;
        tracker.request_stop(); sender.request_stop(); pending_ready.notify_all();
        if (tracker.joinable()) tracker.join();
        if (sender.joinable()) sender.join();
        std::scoped_lock data(pose_lock,frame_lock,pending_lock);
#ifdef PICO_NATIVE_GPU_BUILD
        gpu.stop();
#endif
        pose = {}; rendered = {}; building = {}; pending.reset();
        next_frame = {}; last_packet = {}; submitted = 0; suspended = false;
    }
    ~Runtime() { stop(); }
};
Runtime rt;

HmdMatrix34_t transform(const float *p, const float *q) {
    const auto [x,y,z,w] = std::array{q[0],q[1],q[2],q[3]};
    return {{{1-2*(y*y+z*z),2*(x*y-z*w),2*(x*z+y*w),p[0]},
             {2*(x*y+z*w),1-2*(x*x+z*z),2*(y*z-x*w),p[1]},
             {2*(x*z-y*w),2*(y*z+x*w),1-2*(x*x+y*y),p[2]}}};
}
HmdMatrix34_t identity() { return {{{1,0,0,0},{0,1,0,0},{0,0,1,0}}}; }

TrackedDevicePose_t device(const Tracking &t,uint32_t i) {
    TrackedDevicePose_t p{};
    if (i > 2) return p;
    const auto *c = i ? &t.hands[i-1] : nullptr;
    const auto *q = c?c->quat:t.quat;
    const auto *pos = c?c->xyz:t.xyz;
    p.bDeviceIsConnected = c?c->active:t.active;
    const float norm=q[0]*q[0]+q[1]*q[1]+q[2]*q[2]+q[3]*q[3];
    p.bPoseIsValid = p.bDeviceIsConnected && norm >= 0.8f && norm <= 1.2f
        && std::all_of(pos,pos+3,[](float x){return std::isfinite(x);});
    p.eTrackingResult = p.bPoseIsValid ? TrackingResult_Running_OK : TrackingResult_Uninitialized;
    p.mDeviceToAbsoluteTracking = p.bPoseIsValid?transform(pos,q):identity();
    std::copy_n(c?c->velocity:t.velocity,3,p.vVelocity.v);
    std::copy_n(c?c->angular:t.angular,3,p.vAngularVelocity.v);
    return p;
}
void poses(TrackedDevicePose_t *out,uint32_t count,const Tracking &t) {
    if (!out) return;
    for (uint32_t i=0;i<std::min(count,k_unMaxTrackedDeviceCount);++i) out[i]=device(t,i);
}
void projection(EVREye eye,const Tracking &t,float &l,float &r,float &top,float &bottom) {
    const auto *f=t.fov[eye==Eye_Right];
    if (f[0]<0 && f[1]>0 && f[2]>0 && f[3]<0 &&
        std::all_of(f,f+4,[](float x){return std::isfinite(x)&&std::abs(x)<1.55f;})) {
        l=std::tan(f[0]); r=std::tan(f[1]); top=-std::tan(f[2]); bottom=-std::tan(f[3]);
    } else { l=-1; r=1; top=-1; bottom=1; }
}
void impl(GetRecommendedRenderTargetSizeTag,uint32_t *w,uint32_t *h) {
    const auto t=rt.latest();
    if(w) *w=t.width?t.width:2160;
    if(h) *h=t.height?t.height:2160;
}
void impl(GetProjectionRawTag,EVREye e,float *l,float *r,float *top,float *bottom) {
    float a,b,c,d; projection(e,rt.latest(),a,b,c,d);
    if(l) *l=a; if(r) *r=b; if(top) *top=c; if(bottom) *bottom=d;
}
HmdMatrix44_t impl(GetProjectionMatrixTag,EVREye e,float n,float f) {
    if (!(n>0 && f>n)) return {};
    float l,r,t,b; projection(e,rt.latest(),l,r,t,b);
    return {{{2/(r-l),0,(r+l)/(r-l),0},{0,2/(b-t),-(b+t)/(b-t),0},
             {0,0,-(f+n)/(f-n),-2*f*n/(f-n)},{0,0,-1,0}}};
}
HmdMatrix34_t impl(GetEyeToHeadTransformTag,EVREye e) {
    auto m=identity();const float ipd=rt.latest().ipd;
    m.m[0][3]=(e==Eye_Right?0.5f:-0.5f)*(ipd>0.04f&&ipd<0.09f?ipd:0.064f);
    return m;
}
void impl(GetDeviceToAbsoluteTrackingPoseTag,ETrackingUniverseOrigin,float,TrackedDevicePose_t *p,uint32_t n) { poses(p,n,rt.latest()); }
HmdMatrix34_t impl(GetSeatedZeroPoseToStandingAbsoluteTrackingPoseTag) { return identity(); }
HmdMatrix34_t impl(GetRawZeroPoseToStandingAbsoluteTrackingPoseTag) { return identity(); }
void impl(GetDXGIOutputInfoTag,int32_t *index) { if(index) *index=-1; }
int32_t impl(GetD3D9AdapterIndexTag) { return -1; }
void impl(GetOutputDeviceTag,uint64_t *out,ETextureType,VkInstance_T*) { if(out) *out=0; }
bool impl(IsTrackedDeviceConnectedTag,TrackedDeviceIndex_t i) { return device(rt.latest(),i).bDeviceIsConnected; }
ETrackedDeviceClass impl(GetTrackedDeviceClassTag,TrackedDeviceIndex_t i) {
    return i==0?TrackedDeviceClass_HMD:i<3?TrackedDeviceClass_Controller:TrackedDeviceClass_Invalid;
}
ETrackedControllerRole impl(GetControllerRoleForTrackedDeviceIndexTag,TrackedDeviceIndex_t i) {
    return i==1?TrackedControllerRole_LeftHand:i==2?TrackedControllerRole_RightHand:TrackedControllerRole_Invalid;
}
TrackedDeviceIndex_t impl(GetTrackedDeviceIndexForControllerRoleTag,ETrackedControllerRole role) {
    return role==TrackedControllerRole_LeftHand?1:role==TrackedControllerRole_RightHand?2:k_unTrackedDeviceIndexInvalid;
}
uint32_t impl(GetSortedTrackedDeviceIndicesOfClassTag,ETrackedDeviceClass c,TrackedDeviceIndex_t *out,uint32_t size,TrackedDeviceIndex_t) {
    uint32_t n=0; const auto t=rt.latest();
    for (uint32_t i=0;i<3;++i) if (impl(GetTrackedDeviceClassTag{},i)==c && device(t,i).bDeviceIsConnected) {
        if (out && n<size) out[n]=i; ++n;
    }
    return n;
}
const char *impl(GetRuntimeVersionTag) { return "pico-native-openvr/0.1"; }
EVRInitError impl(SetSDKVersionTag,uint32_t,uint32_t,uint32_t) { return VRInitError_None; }
bool impl(IsInputAvailableTag) { return rt.latest().active; }
float impl(GetFloatTrackedDevicePropertyTag,TrackedDeviceIndex_t i,ETrackedDeviceProperty p,ETrackedPropertyError *error) {
    const auto t=rt.latest();
    if (error) *error=TrackedProp_Success;
    if (i==0 && p==Prop_DisplayFrequency_Float) return t.refresh>0?t.refresh:90;
    if (i==0 && p==Prop_UserIpdMeters_Float) return t.ipd>0?t.ipd:0.064f;
    if (error) *error=TrackedProp_UnknownProperty;
    return 0;
}
uint32_t copy_string(const char *s,char *out,uint32_t size) {
    auto n=uint32_t(std::strlen(s)+1);
    if(out&&size>=n) std::memcpy(out,s,n);
    else if(out&&size) *out=0;
    return n;
}
uint32_t impl(GetStringTrackedDevicePropertyTag,TrackedDeviceIndex_t i,ETrackedDeviceProperty p,char *out,uint32_t size,ETrackedPropertyError *error) {
    const char *s=nullptr;
    if(i<3 && p==Prop_TrackingSystemName_String) s="pico-native-openvr";
    if(i<3 && p==Prop_ManufacturerName_String) s="PICO";
    if(i<3 && p==Prop_ModelNumber_String) s=i==0?"PICO HMD":i==1?"PICO left controller":"PICO right controller";
    if (!s) { if(error) *error=TrackedProp_UnknownProperty; if(out&&size) *out=0; return 0; }
    const uint32_t n=copy_string(s,out,size);
    if(error) *error=size>=n?TrackedProp_Success:TrackedProp_BufferTooSmall;
    return n;
}
bool impl(GetControllerStateTag,TrackedDeviceIndex_t i,VRControllerState_t *out,uint32_t size) {
    if(!out || size!=sizeof(*out) || i<1 || i>2) return false;
    *out={};
    const auto t=rt.latest();const auto &c=t.hands[i-1];
    if(!c.active) return false;
    out->unPacketNum=uint32_t(t.timestamp);
    out->rAxis[0]={c.joy_x,c.joy_y};
    out->rAxis[1]={c.trigger,0};
    if(c.trigger>0.5f) out->ulButtonPressed |= 1ull<<k_EButton_SteamVR_Trigger;
    if(c.grip>0.5f) out->ulButtonPressed |= 1ull<<k_EButton_Grip;
    return true;
}
bool impl(GetControllerStateWithPoseTag,ETrackingUniverseOrigin,TrackedDeviceIndex_t i,VRControllerState_t *out,uint32_t size,TrackedDevicePose_t *p) {
    if(p) *p=device(rt.latest(),i);
    return impl(GetControllerStateTag{},i,out,size);
}
void impl(SetTrackingSpaceTag,ETrackingUniverseOrigin o) { rt.origin=o; }
ETrackingUniverseOrigin impl(GetTrackingSpaceTag) { return rt.origin; }
EVRCompositorError impl(WaitGetPosesTag,TrackedDevicePose_t *p,uint32_t n,TrackedDevicePose_t *g,uint32_t gn) {
    std::lock_guard lock(rt.frame_lock);
    if(Clock::now()<rt.next_frame) std::this_thread::sleep_until(rt.next_frame);
    const auto t=rt.latest();
    const float hz=std::isfinite(t.refresh)&&t.refresh>=30&&t.refresh<=144?t.refresh:90;
    rt.next_frame=Clock::now()+std::chrono::microseconds(int(1'000'000/hz));
    rt.rendered=t;rt.submitted=0;rt.building={};
    poses(p,n,t);poses(g,gn,t);
    return t.active&&!rt.suspended?VRCompositorError_None:VRCompositorError_DoNotHaveFocus;
}
EVRCompositorError impl(GetLastPosesTag,TrackedDevicePose_t *p,uint32_t n,TrackedDevicePose_t *g,uint32_t gn) {
    std::lock_guard lock(rt.frame_lock);poses(p,n,rt.rendered);poses(g,gn,rt.rendered);return VRCompositorError_None;
}
EVRCompositorError impl(GetLastPoseForTrackedDeviceIndexTag,TrackedDeviceIndex_t i,TrackedDevicePose_t *p,TrackedDevicePose_t *g) {
    if(i>=k_unMaxTrackedDeviceCount) return VRCompositorError_IndexOutOfRange;
    std::lock_guard lock(rt.frame_lock);const auto d=device(rt.rendered,i);
    if(p) *p=d; if(g) *g=d; return VRCompositorError_None;
}
bool impl(CanRenderSceneTag) { return rt.latest().active&&!rt.suspended; }
void impl(SuspendRenderingTag,bool suspended) { rt.suspended=suspended; }
void impl(ClearLastSubmittedFrameTag) {
    std::scoped_lock lock(rt.frame_lock,rt.pending_lock); rt.submitted=0;rt.building={};rt.pending.reset();
}
void impl(PostPresentHandoffTag) {}
uint32_t impl(GetVulkanInstanceExtensionsRequiredTag,char *s,uint32_t n){ return copy_string("",s,n); }
uint32_t impl(GetVulkanDeviceExtensionsRequiredTag,VkPhysicalDevice_T *device,char *s,uint32_t n){
#ifdef PICO_NATIVE_GPU_BUILD
    if(gpu_requested()&&supports_fd(device)) return copy_string("VK_KHR_external_memory_fd VK_KHR_external_semaphore_fd",s,n);
#else
    (void)device;
#endif
    return copy_string("",s,n);
}
EVRCompositorError impl(SubmitTag,EVREye eye,const Texture_t *tex,const VRTextureBounds_t *bounds,EVRSubmitFlags flags) {
    if (eye!=Eye_Left && eye!=Eye_Right) return VRCompositorError_IndexOutOfRange;
    if (!tex || !tex->handle || tex->eType!=TextureType_Vulkan || flags!=Submit_Default)
        return VRCompositorError_InvalidTexture;
    std::lock_guard lock(rt.frame_lock);
    const auto &p=rt.rendered;
    if (!device(p,0).bPoseIsValid || p.timestamp<=0 || rt.suspended) return VRCompositorError_DoNotHaveFocus;
    const auto bit=1u<<unsigned(eye);
    if (rt.submitted & bit) return VRCompositorError_AlreadySubmitted;
    const auto &vk=*static_cast<const VRVulkanTextureData_t*>(tex->handle);
    const auto mode=p.config[5];
    const bool large=p.width>=3000;
    const auto w=encoded_dimension(p.width,mode,large), h=encoded_dimension(p.height,mode,large);
    if(gpu_requested()){
#ifdef PICO_NATIVE_GPU_BUILD
        auto &gpu=rt.gpu;
        const GpuShape shape{w,h,std::isfinite(p.refresh)?uint32_t(std::clamp(p.refresh,30.f,144.f)):0u,p.config[2]};
        if(!rt.submitted){
            gpu.capture_ns=realtime_ns();
            gpu.capture_pair_us=0;
            if(!gpu.connected()) return VRCompositorError_RequestFailed;
            if(!gpu.prepare(p,vk,shape))return VRCompositorError_RequestFailed;
            if(!gpu.connected())return VRCompositorError_RequestFailed;
        }
        const auto start=Clock::now();
        if(gpu.owner.shape!=shape || !compute_eye(gpu.owner,vk,bounds?*bounds:VRTextureBounds_t{0,0,1,1},eye,mode,large)){
            gpu.close_socket();gpu.owner.reset();gpu.retry=Clock::now()+1s;++gpu.drops;
            return VRCompositorError_RequestFailed;
        }
        gpu.capture_pair_us+=std::chrono::duration_cast<std::chrono::microseconds>(Clock::now()-start).count();
        rt.submitted|=bit;
        if(rt.submitted==3 && !gpu.submit_pair(p))return VRCompositorError_RequestFailed;
        return VRCompositorError_None;
#else
        return VRCompositorError_RequestFailed;
#endif
    }
    if(mode>2 || !copy_eye(vk,bounds?*bounds:VRTextureBounds_t{0,0,1,1},w,h,mode,large,rt.building.eyes[eye])) {
        rt.building={};rt.submitted=0;return VRCompositorError_TextureUsesUnsupportedFormat;
    }
    rt.submitted |= bit;
    if (rt.submitted==3) {
        auto &h=rt.building.header;
        h.width=w;h.height=encoded_dimension(p.height,mode,large);h.pose_ns=p.timestamp;
        h.capture_ns=std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::chrono::system_clock::now().time_since_epoch()).count();
        std::copy_n(p.quat,4,h.quat);std::copy_n(p.xyz,3,h.xyz);
        rt.publish(std::move(rt.building));rt.building={};
    }
    return VRCompositorError_None;
}

#include "input.h"

template<typename Tag,typename R,typename... Args>
R call(const char *name,Args... args) {
    if constexpr (requires { impl(Tag{},args...); }) {
        try { return impl(Tag{},args...); }
        catch (...) { std::fprintf(stderr,"pico-native-openvr: %s failed\n",name); }
    } else {
        static std::atomic_flag logged;
        if (!logged.test_and_set()) std::fprintf(stderr,"pico-native-openvr: unsupported method %s\n",name);
    }
    if constexpr (std::is_same_v<R,EVRCompositorError>) return VRCompositorError_RequestFailed;
    else if constexpr (std::is_same_v<R,EVRInputError>) return VRInputError_NoData;
    else if constexpr (std::is_same_v<R,EVRInitError>) return VRInitError_Init_InterfaceNotFound;
    else if constexpr (std::is_same_v<R,EVRFirmwareError>) return VRFirmwareError_Fail;
    else if constexpr (std::is_same_v<R,const char *>) return "";
    else if constexpr (!std::is_void_v<R>) return {};
}
#include "abi_classes.inc"


class Core final : public IVRClientCore {
    void *interface(const char *name) {
        if (!name) return nullptr;
        return select_interface(name);
    }
    EVRInitError Init(EVRApplicationType type,const char*) override {
        if (type!=VRApplication_Scene && type!=VRApplication_Utility && type!=VRApplication_Background)
            return VRInitError_Init_InvalidApplicationType;
#ifndef PICO_NATIVE_GPU_BUILD
        if(gpu_requested()) {
            std::fprintf(stderr,"pico-native-openvr: rebuild with PICO_NATIVE_GPU_BUILD=1\n");
            return VRInitError_Init_Internal;
        }
#endif
        if (!BIsHmdPresent()) return VRInitError_Init_HmdNotFound;
        // Proton asks for presence and Vulkan extensions immediately after a
        // background init. Leave the socket-based presence check synchronous;
        // only a real client needs tracking and frame workers.
        if (type!=VRApplication_Background) {
            try { rt.start(); } catch (...) { rt.stop();return VRInitError_Init_Internal; }
        }
        return VRInitError_None;
    }
    void Cleanup() override {
        rt.stop();
        reset_input();
        std::fprintf(stderr,"pico-native-openvr: sent=%llu dropped=%llu\n",
            static_cast<unsigned long long>(rt.sent.load()),static_cast<unsigned long long>(rt.dropped.load()));
    }
    EVRInitError IsInterfaceVersionValid(const char *name) override {
        return interface(name)?VRInitError_None:VRInitError_Init_InterfaceNotFound;
    }
    void *GetGenericInterface(const char *name,EVRInitError *error) override {
        auto *p=interface(name);
        if(error) *error=p?VRInitError_None:VRInitError_Init_InterfaceNotFound;
        if(!p) std::fprintf(stderr,"pico-native-openvr: unsupported ABI %s\n",name?name:"(null)");
        return p;
    }
    bool BIsHmdPresent() override {
        if(rt.active) return rt.latest().active;
        const auto path=socket_path("tracking");struct stat s{};
        return !path.empty()&&!lstat(path.c_str(),&s)&&S_ISSOCK(s.st_mode)&&s.st_uid==geteuid();
    }
    const char *GetEnglishStringForHmdError(EVRInitError) override { return "PICO native OpenVR initialization error"; }
    const char *GetIDForVRInitError(EVRInitError) override { return "PICO_NATIVE_OPENVR_INIT_ERROR"; }
};
Core core;
}
extern "C" __attribute__((visibility("default"))) void *VRClientCoreFactory(const char *name,int *code) {
    const bool ok=name&&!std::strcmp(name,vr::IVRClientCore_Version);
    if(code) *code=ok?0:vr::VRInitError_Init_InterfaceNotFound;
    return ok?static_cast<vr::IVRClientCore*>(&pico_openvr::core):nullptr;
}


// Proton's Unix loader resolves this legacy symbol even when the game
// uses VRClientCoreFactory. Do not advertise a legacy IHmdSystem ABI.
extern "C" __attribute__((visibility("default"))) void *HmdSystemFactory(const char *,int *code) {
    if(code) *code=vr::VRInitError_Init_InterfaceNotFound;
    return nullptr;
}
