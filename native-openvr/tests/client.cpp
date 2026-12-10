#include <vulkan/vulkan.h>
#include <openvr.h>
#include <cassert>
#include <cmath>
#include <cstdio>
#include <thread>
#include <chrono>
using namespace vr;
using namespace std::chrono_literals;
void vk_ok(VkResult result) {
    if(result!=VK_SUCCESS) { std::fprintf(stderr,"Vulkan error %d\n",result);std::abort(); }
}
int main(int argc,char **argv) {
    assert(argc==2);
    EVRInitError error{};
    auto *hmd=VR_Init(&error,VRApplication_Scene);
    assert(hmd && error==VRInitError_None);
    auto *comp=VRCompositor();auto *input=VRInput();
    assert(comp && input);
    assert(VR_GetGenericInterface("IVRSystem_999",&error)==nullptr && error==VRInitError_Init_InterfaceNotFound);
    uint32_t w=0,h=0;
    for(int i=0;i<50 && (hmd->GetRecommendedRenderTargetSize(&w,&h),w!=480);++i) std::this_thread::sleep_for(10ms);
    assert(w==480 && h==480);
    assert(input->SetActionManifestPath(argv[1])==VRInputError_None);
    VRActiveActionSet_t set{};VRActionHandle_t trigger=0,stick=0,pose=0;
    assert(input->GetActionSetHandle("/actions/main",&set.ulActionSet)==VRInputError_None);
    assert(input->GetActionHandle("/actions/main/in/fire",&trigger)==VRInputError_None);
    assert(input->GetActionHandle("/actions/main/in/move",&stick)==VRInputError_None);
    assert(input->GetActionHandle("/actions/main/in/grip_pose",&pose)==VRInputError_None);
    assert(input->UpdateActionState(&set,sizeof(set),1)==VRInputError_None);
    InputDigitalActionData_t click{};InputAnalogActionData_t move{};InputPoseActionData_t hand{};
    assert(input->GetDigitalActionData(trigger,&click,sizeof(click),0)==VRInputError_None && click.bActive && click.bState && click.bChanged);
    assert(input->GetAnalogActionData(stick,&move,sizeof(move),0)==VRInputError_None && move.bActive && move.x==0.25f);
    assert(input->GetPoseActionDataForNextFrame(pose,TrackingUniverseStanding,&hand,sizeof(hand),0)==VRInputError_None && hand.pose.bPoseIsValid);
    assert(input->UpdateActionState(&set,sizeof(set),1)==VRInputError_None);
    assert(input->GetDigitalActionData(trigger,&click,sizeof(click),0)==VRInputError_None && click.bState && !click.bChanged);

    VkInstance inst{}; VkInstanceCreateInfo ici{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
    vk_ok(vkCreateInstance(&ici,nullptr,&inst));
    uint32_t count=1;VkPhysicalDevice phys{};
    const auto e=vkEnumeratePhysicalDevices(inst,&count,&phys);
    assert((e==VK_SUCCESS||e==VK_INCOMPLETE)&&count==1);
    uint32_t qn=0;vkGetPhysicalDeviceQueueFamilyProperties(phys,&qn,nullptr);
    auto *qs=new VkQueueFamilyProperties[qn];vkGetPhysicalDeviceQueueFamilyProperties(phys,&qn,qs);
    uint32_t family=0;while(family<qn&&!(qs[family].queueFlags&VK_QUEUE_GRAPHICS_BIT)) ++family;
    delete[] qs; assert(family<qn);
    VkDeviceQueueCreateInfo qi{VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};float priority=1;
    qi.queueFamilyIndex=family;qi.queueCount=1;qi.pQueuePriorities=&priority;
    VkDeviceCreateInfo di{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO};di.queueCreateInfoCount=1;di.pQueueCreateInfos=&qi;
    VkDevice dev{};vk_ok(vkCreateDevice(phys,&di,nullptr,&dev));
    VkQueue queue{};vkGetDeviceQueue(dev,family,0,&queue);
    VkCommandPoolCreateInfo pi{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};pi.queueFamilyIndex=family;
    VkCommandPool pool{};vk_ok(vkCreateCommandPool(dev,&pi,nullptr,&pool));
    VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
    ai.commandPool=pool;ai.level=VK_COMMAND_BUFFER_LEVEL_PRIMARY;ai.commandBufferCount=1;
    VkCommandBuffer cmd{};vk_ok(vkAllocateCommandBuffers(dev,&ai,&cmd));
    VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    vk_ok(vkBeginCommandBuffer(cmd,&bi));
    VkImage images[2]{};VkDeviceMemory mem[2]{};VkPhysicalDeviceMemoryProperties mp{};
    vkGetPhysicalDeviceMemoryProperties(phys,&mp);
    for(unsigned i=0;i<2;++i) {
        VkImageCreateInfo ii{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
        ii.imageType=VK_IMAGE_TYPE_2D;ii.format=VK_FORMAT_R8G8B8A8_UNORM;ii.extent={32,16,1};
        ii.mipLevels=1;ii.arrayLayers=1;ii.samples=VK_SAMPLE_COUNT_1_BIT;ii.tiling=VK_IMAGE_TILING_OPTIMAL;
        ii.usage=VK_IMAGE_USAGE_TRANSFER_DST_BIT|VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        vk_ok(vkCreateImage(dev,&ii,nullptr,&images[i]));
        VkMemoryRequirements req{};vkGetImageMemoryRequirements(dev,images[i],&req);
        uint32_t type=0;while(type<mp.memoryTypeCount&&!(req.memoryTypeBits&(1u<<type)))++type;assert(type<mp.memoryTypeCount);
        VkMemoryAllocateInfo mi{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};mi.allocationSize=req.size;mi.memoryTypeIndex=type;
        vk_ok(vkAllocateMemory(dev,&mi,nullptr,&mem[i]));vk_ok(vkBindImageMemory(dev,images[i],mem[i],0));
        VkImageMemoryBarrier b{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
        b.dstAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;b.oldLayout=VK_IMAGE_LAYOUT_UNDEFINED;
        b.newLayout=VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;b.srcQueueFamilyIndex=b.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;
        b.image=images[i];b.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,0,0,nullptr,0,nullptr,1,&b);
        VkClearColorValue color{};color.float32[i*2]=1;color.float32[3]=1;
        vkCmdClearColorImage(cmd,images[i],VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,&color,1,&b.subresourceRange);
        b.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;b.dstAccessMask=VK_ACCESS_TRANSFER_READ_BIT;
        b.oldLayout=VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;b.newLayout=VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,0,0,nullptr,0,nullptr,1,&b);
    }
    vk_ok(vkEndCommandBuffer(cmd));VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    si.commandBufferCount=1;si.pCommandBuffers=&cmd;vk_ok(vkQueueSubmit(queue,1,&si,VK_NULL_HANDLE));
    TrackedDevicePose_t p[3]{};
    assert(comp->WaitGetPoses(p,3,nullptr,0)==VRCompositorError_None && p[0].bPoseIsValid && p[0].mDeviceToAbsoluteTracking.m[0][3]==0.125f);
    for(unsigned i=0;i<2;++i) {
        VRVulkanTextureData_t data{reinterpret_cast<uint64_t>(images[i]),dev,phys,inst,queue,family,32,16,VK_FORMAT_R8G8B8A8_UNORM,1};
        Texture_t tex{&data,TextureType_Vulkan,ColorSpace_Gamma};
        assert(comp->Submit(i?Eye_Right:Eye_Left,&tex)==VRCompositorError_None);
        assert(comp->Submit(i?Eye_Right:Eye_Left,&tex)==VRCompositorError_AlreadySubmitted);
    }
    std::this_thread::sleep_for(100ms);
    for(unsigned i=0;i<2;++i){vkDestroyImage(dev,images[i],nullptr);vkFreeMemory(dev,mem[i],nullptr);}
    vkDestroyCommandPool(dev,pool,nullptr);vkDestroyDevice(dev,nullptr);vkDestroyInstance(inst,nullptr);
    VR_Shutdown();
    std::puts("OpenVR loader, tracked pose, action bindings, Vulkan stereo Submit passed");
}
