// Included from runtime.cpp after shared pose helpers and generated dispatch tags.
using Json = nlohmann::json;
namespace fs = std::filesystem;
struct Binding { unsigned hand; std::string component, slot; };
struct Action {
    std::string type, set;
    std::vector<Binding> bindings;
};
struct InputState {
    std::unordered_map<std::string,uint64_t> actions, sets;
    std::unordered_map<uint64_t,Action> details;
    std::unordered_map<uint64_t,uint64_t> active_sets;
    Tracking now{}, prev{};
};
std::mutex input_mutex;
InputState input;
void reset_input() { std::lock_guard lock(input_mutex); input={}; }
constexpr const char *hand_path(unsigned i) { return i==1?"/user/hand/left":"/user/hand/right"; }
unsigned path_hand(std::string_view path) {
    for(unsigned i=1;i<=2;++i) if(path==hand_path(i) || path.starts_with(std::string(hand_path(i))+"/")) return i;
    return 0;
}
Json read_json(const fs::path &path) {
    if (!fs::is_regular_file(path) || fs::file_size(path)>4*1024*1024) throw std::runtime_error("invalid input JSON");
    std::ifstream file(path); return Json::parse(file);
}
EVRInputError impl(SetActionManifestPathTag,const char *name) {
    if (!name || !*name) return VRInputError_InvalidParam;
    InputState next;
    auto manifest_path=fs::path(name);
    Json manifest;
    try { manifest=read_json(manifest_path); } catch (...) { return VRInputError_MismatchedActionManifest; }
    uint64_t id=16;
    for (const auto &set:manifest.value("action_sets",Json::array()))
        next.sets.try_emplace(set.at("name").get<std::string>(),id++);
    for (const auto &entry:manifest.value("actions",Json::array())) {
        const auto key=entry.at("name").get<std::string>();
        const auto slash=key.find('/',9);
        if(slash==std::string::npos || !key.starts_with("/actions/")) continue;
        const auto set=key.substr(0,slash);
        if(!next.sets.contains(set)) next.sets.emplace(set,id++);
        if(next.actions.try_emplace(key,id).second) next.details.emplace(id++,Action{entry.at("type").get<std::string>(),set,{}});
    }
    fs::path file;
    for (std::string_view profile:{"oculus_touch","knuckles"}) {
        for(const auto &m:manifest.value("default_bindings",Json::array()))
            if(m.value("controller_type","")==profile) { file=m.at("binding_url").get<std::string>(); break; }
        if(!file.empty()) break;
    }
    const char *override_path=std::getenv("PICO_OPENVR_BINDINGS");
    if (override_path && *override_path) file=override_path;
    if(!file.empty()) {
        try {
            auto doc=read_json(file.is_absolute()?file:manifest_path.parent_path()/file);
            auto add=[&](std::string target,std::string path,std::string slot){
                auto it=next.actions.find(target); const auto hand=path_hand(path);
                if(it==next.actions.end() || !hand) return;
                next.details.at(it->second).bindings.push_back({hand,path.substr(std::strlen(hand_path(hand))),std::move(slot)});
            };
            for(const auto &[set,bindings]:doc.at("bindings").items()) {
                (void)set;
                for(const auto &source:bindings.value("sources",Json::array())) {
                    for(const auto &[slot,value]:source.at("inputs").items())
                        if(value.is_object()) add(value.value("output",""),source.at("path").get<std::string>(),slot);
                }
                for(const auto *kind:{"poses","haptics"})
                    for(const auto &source:bindings.value(kind,Json::array()))
                        add(source.value("output",""),source.at("path").get<std::string>(),kind);
            }
        } catch (...) { return VRInputError_MismatchedActionManifest; }
    } else {
        std::fprintf(stderr,"pico-native-openvr: no Touch/Index bindings; use PICO_OPENVR_BINDINGS\n");
    }
    std::lock_guard lock(input_mutex);
    input=std::move(next);
    return VRInputError_None;
}
EVRInputError handle(const std::unordered_map<std::string,uint64_t>& map,const char *name,uint64_t *out) {
    if(!name||!out) return VRInputError_InvalidParam;
    auto it=map.find(name);
    *out=it==map.end()?0:it->second;
    return *out?VRInputError_None:VRInputError_NameNotFound;
}
EVRInputError impl(GetActionSetHandleTag,const char *name,VRActionSetHandle_t *out) { std::lock_guard lock(input_mutex);return handle(input.sets,name,out); }
EVRInputError impl(GetActionHandleTag,const char *name,VRActionHandle_t *out) { std::lock_guard lock(input_mutex);return handle(input.actions,name,out); }
EVRInputError impl(GetInputSourceHandleTag,const char *name,VRInputValueHandle_t *out) {
    if(!name||!out) return VRInputError_InvalidParam;
    *out=path_hand(name);
    return *out?VRInputError_None:VRInputError_NameNotFound;
}
EVRInputError impl(UpdateActionStateTag,VRActiveActionSet_t *sets,uint32_t stride,uint32_t n) {
    if(stride!=sizeof(VRActiveActionSet_t) || (n&&!sets) || n>256) return VRInputError_InvalidParam;
    const auto current=rt.latest();
    std::lock_guard lock(input_mutex);
    input.prev=input.now;input.now=current;input.active_sets.clear();
    for(uint32_t i=0;i<n;++i) input.active_sets[sets[i].ulActionSet]=sets[i].ulRestrictedToDevice;
    return VRInputError_None;
}
bool match_binding(const Action &a,const Binding &b,VRInputValueHandle_t restriction) {
    const auto it=input.active_sets.find(input.sets.at(a.set));
    return it!=input.active_sets.end() && (!it->second || it->second==b.hand)
        && (!restriction || restriction==b.hand) && input.now.hands[b.hand-1].active;
}
std::optional<std::array<float,2>> value(const Binding &b,const Controller &c) {
    const auto f=[&](unsigned bit){return (c.buttons&(1u<<bit))?1.f:0.f;};
    const auto p=std::string_view(b.component), s=std::string_view(b.slot);
    float v=0;
    if(p=="/input/joystick" || p=="/input/thumbstick"){
        if(s=="position") return std::array{c.joy_x,c.joy_y};
        if(s=="click") v=f(5);else if(s=="touch") v=f(4);else return {};
    } else if(p=="/input/trigger"){
        if(s=="pull" || s=="value") v=c.trigger;
        else if(s=="click") v=f(6);else if(s=="touch") v=f(7);else return {};
    } else if(p=="/input/grip" || p=="/input/squeeze"){
        if(s=="pull" || s=="value" || s=="force") v=c.grip;
        else if(s=="click") v=f(9);else return {};
    } else if(p=="/input/a" || p=="/input/x"){
        if(s=="click") v=f(0);else if(s=="touch") v=f(1);else return {};
    } else if(p=="/input/b" || p=="/input/y"){
        if(s=="click") v=f(2);else if(s=="touch") v=f(3);else return {};
    } else if(p=="/input/system" || p=="/input/application_menu" || p=="/input/menu"){
        if(s!="click") return {};
        v=f(p=="/input/system"?8:12);
    } else if(p=="/input/thumbrest" && s=="touch") v=f(13);
    else return {};
    return std::array{v,0.f};
}
template<typename T>
EVRInputError action(VRActionHandle_t id,T *out,uint32_t size,VRInputValueHandle_t restriction) {
    if(!out || size!=sizeof(*out) || restriction>2) return VRInputError_InvalidParam;
    *out={};
    std::lock_guard lock(input_mutex);
    const auto found=input.details.find(id);
    if(found==input.details.end()) return VRInputError_InvalidHandle;
    const auto &a=found->second;
    if constexpr(std::is_same_v<T,InputDigitalActionData_t>) {
        if(a.type!="boolean") return VRInputError_WrongType;
    } else if constexpr(std::is_same_v<T,InputAnalogActionData_t>) {
        if(a.type!="vector1" && a.type!="vector2" && a.type!="vector3") return VRInputError_WrongType;
    } else if(a.type!="pose") return VRInputError_WrongType;
    float quality=-1;
    for(const auto &b:a.bindings) if(match_binding(a,b,restriction)) {
        if constexpr(std::is_same_v<T,InputPoseActionData_t>) {
            if(b.slot=="poses") { out->bActive=true;out->activeOrigin=b.hand;out->pose=device(input.now,b.hand);break; }
        } else {
            const auto &cur=input.now.hands[b.hand-1], &prev=input.prev.hands[b.hand-1];
            if(auto v=value(b,cur)){
                const auto score=std::hypot((*v)[0],(*v)[1]);
                if(score<=quality) continue;
                quality=score;
                const auto old=prev.active?value(b,prev).value_or(std::array{0.f,0.f}):std::array{0.f,0.f};
                out->bActive=true;out->activeOrigin=b.hand;
                if constexpr(std::is_same_v<T,InputDigitalActionData_t>) {
                    out->bState=(*v)[0]>0.5f;out->bChanged=out->bState!=(old[0]>0.5f);
                } else {
                    out->x=(*v)[0];out->y=(*v)[1];out->deltaX=out->x-old[0];out->deltaY=out->y-old[1];
                }
            }
        }
    }
    return VRInputError_None;
}
EVRInputError impl(GetDigitalActionDataTag,VRActionHandle_t id,InputDigitalActionData_t *p,uint32_t n,VRInputValueHandle_t d){return action(id,p,n,d);}
EVRInputError impl(GetAnalogActionDataTag,VRActionHandle_t id,InputAnalogActionData_t *p,uint32_t n,VRInputValueHandle_t d){return action(id,p,n,d);}
EVRInputError impl(GetPoseActionDataRelativeToNowTag,VRActionHandle_t id,ETrackingUniverseOrigin,float,InputPoseActionData_t *p,uint32_t n,VRInputValueHandle_t d){return action(id,p,n,d);}
EVRInputError impl(GetPoseActionDataForNextFrameTag,VRActionHandle_t id,ETrackingUniverseOrigin,InputPoseActionData_t *p,uint32_t n,VRInputValueHandle_t d){return action(id,p,n,d);}
EVRInputError impl(GetOriginTrackedDeviceInfoTag,VRInputValueHandle_t d,InputOriginInfo_t *out,uint32_t n){
    if(!out||n!=sizeof(*out)||d<1||d>2) return VRInputError_InvalidParam;
    *out={};out->devicePath=d;out->trackedDeviceIndex=d;return VRInputError_None;
}
EVRInputError impl(GetActionOriginsTag,VRActionSetHandle_t set,VRActionHandle_t id,VRInputValueHandle_t *out,uint32_t n){
    if(!out||!n||n>256) return VRInputError_InvalidParam;
    std::fill_n(out,n,0);
    std::lock_guard lock(input_mutex);
    const auto it=input.details.find(id);
    if(it==input.details.end() || input.sets.at(it->second.set)!=set) return VRInputError_InvalidHandle;
    uint32_t k=0;unsigned seen=0;
    for(const auto &b:it->second.bindings) if(!(seen&(1u<<b.hand))){
        if(k>=n) return VRInputError_BufferTooSmall;
        seen|=1u<<b.hand;out[k++]=b.hand;
    }
    return VRInputError_None;
}
bool impl(IsUsingLegacyInputTag){std::lock_guard lock(input_mutex);return input.actions.empty();}
