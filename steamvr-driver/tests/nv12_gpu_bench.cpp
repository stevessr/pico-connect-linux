// Standalone deterministic GPU microbenchmark of the production fused shaders.
#include <vulkan/vulkan.h>
#include <stream_aadt_nv12_generated.h>
#include <stream_aadt_nv12_wide_generated.h>
#include <stream_aadt_nv12_lut_generated.h>
#include <stream_aadt_nv12_half_generated.h>
#include <stream_aadt_nv12_halfwide_generated.h>
#include <stream_aadt_nv12_warp_generated.h>
#include <stream_aadt_nv12_warpwide_generated.h>
#include <stream_aadt_nv12_halfwarp_generated.h>
#include <stream_aadt_nv12_halfwarpwide_generated.h>
#include "../stereo_nv12_layout.h"
#include "../gpu_timestamp.h"
#include "../aadt_axis_table.h"
#include <algorithm>
#include <array>
#include <cstdint>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <stdexcept>
#include <vector>

static void check(VkResult r,const char* what){if(r!=VK_SUCCESS)throw std::runtime_error(what);}
struct Push {
    float bounds[4][4]; int32_t decode[4]; float gaze[2]; int32_t large,mode;
    uint32_t width,height,pitch,base_words,layers,quality,lut,axis;
};
static_assert(sizeof(Push)==128);
struct Buffer {VkBuffer buf{};VkDeviceMemory mem{};VkDeviceSize size{};};
struct Bench {
    VkInstance instance{};VkPhysicalDevice phys{};VkDevice dev{};VkQueue queue{};
    VkPhysicalDeviceProperties props{};VkPhysicalDeviceMemoryProperties memprops{};
    uint32_t family=0,bits=0;bool half=false,warp=false;
    VkCommandPool pool{};VkCommandBuffer cmd{};VkFence fence{};VkQueryPool queries{};
    VkImage image{};VkDeviceMemory imem{};VkImageView view{};VkSampler sampler{};
    VkDescriptorSetLayout dsl{};VkDescriptorPool dpool{};VkDescriptorSet sets[2]{};
    VkPipelineLayout layout{};
    struct ComputePipeline {
        const uint32_t* code;
        size_t size;
        int mode;
        bool lut, merge;
        VkPipeline handle;
    };
    std::vector<ComputePipeline> compute_pipelines;
    std::vector<Buffer> buffers;
    ~Bench(){
        if(dev){
            vkDeviceWaitIdle(dev);
            for(const auto& p:compute_pipelines)vkDestroyPipeline(dev,p.handle,nullptr);
            if(dpool)vkDestroyDescriptorPool(dev,dpool,nullptr);
            if(layout)vkDestroyPipelineLayout(dev,layout,nullptr);
            if(dsl)vkDestroyDescriptorSetLayout(dev,dsl,nullptr);
            if(sampler)vkDestroySampler(dev,sampler,nullptr);
            if(view)vkDestroyImageView(dev,view,nullptr);
            if(image)vkDestroyImage(dev,image,nullptr);
            if(imem)vkFreeMemory(dev,imem,nullptr);
            for(auto b:buffers){if(b.buf)vkDestroyBuffer(dev,b.buf,nullptr);if(b.mem)vkFreeMemory(dev,b.mem,nullptr);}
            if(queries)vkDestroyQueryPool(dev,queries,nullptr);
            if(fence)vkDestroyFence(dev,fence,nullptr);
            if(pool)vkDestroyCommandPool(dev,pool,nullptr);
            vkDestroyDevice(dev,nullptr);
        }
        if(instance)vkDestroyInstance(instance,nullptr);
    }
    uint32_t type(uint32_t mask,VkMemoryPropertyFlags flags){
        for(uint32_t i=0;i<memprops.memoryTypeCount;++i)
            if((mask&(1u<<i))&&(memprops.memoryTypes[i].propertyFlags&flags)==flags)return i;
        throw std::runtime_error("memory type unavailable");
    }
    void init(){
        VkApplicationInfo app{VK_STRUCTURE_TYPE_APPLICATION_INFO};app.pApplicationName="pico-nv12-bench";app.apiVersion=VK_API_VERSION_1_2;
        VkInstanceCreateInfo ii{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};ii.pApplicationInfo=&app;
        check(vkCreateInstance(&ii,nullptr,&instance),"Vulkan 1.2 instance");
        uint32_t n=0;check(vkEnumeratePhysicalDevices(instance,&n,nullptr),"enumerate GPU");
        std::vector<VkPhysicalDevice> devices(n);check(vkEnumeratePhysicalDevices(instance,&n,devices.data()),"enumerate GPU");
        int selected=-1;bool explicit_gpu=false;
        if(const char* e=std::getenv("PICO_VR_BENCH_GPU")){selected=std::stoi(e);explicit_gpu=true;}
        int score=-1;
        for(unsigned i=0;i<n;++i){
            if(explicit_gpu&&int(i)!=selected)continue;
            VkPhysicalDeviceProperties p{};vkGetPhysicalDeviceProperties(devices[i],&p);
            if(p.apiVersion<VK_API_VERSION_1_2||!p.limits.timestampComputeAndGraphics)continue;
            uint32_t qn=0;vkGetPhysicalDeviceQueueFamilyProperties(devices[i],&qn,nullptr);
            std::vector<VkQueueFamilyProperties> q(qn);vkGetPhysicalDeviceQueueFamilyProperties(devices[i],&qn,q.data());
            for(unsigned j=0;j<qn;++j)if((q[j].queueFlags&VK_QUEUE_COMPUTE_BIT)&&q[j].timestampValidBits){
                int s=p.deviceType==VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU?2:1;
                if(s>score){phys=devices[i];props=p;family=j;bits=q[j].timestampValidBits;score=s;}
                break;
            }
        }
        if(!phys)throw std::runtime_error("no selected Vulkan 1.2 compute timestamp device");
        vkGetPhysicalDeviceMemoryProperties(phys,&memprops);
        VkPhysicalDeviceSubgroupProperties sub{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
        VkPhysicalDeviceProperties2 p2{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};p2.pNext=&sub;vkGetPhysicalDeviceProperties2(phys,&p2);
        warp=sub.subgroupSize==32&&(sub.supportedStages&VK_SHADER_STAGE_COMPUTE_BIT)&&
            (sub.supportedOperations&VK_SUBGROUP_FEATURE_BASIC_BIT)&&(sub.supportedOperations&VK_SUBGROUP_FEATURE_SHUFFLE_BIT);
        VkPhysicalDeviceShaderFloat16Int8Features f{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES};
        VkPhysicalDeviceFeatures2 f2{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2};f2.pNext=&f;vkGetPhysicalDeviceFeatures2(phys,&f2);half=f.shaderFloat16;f.shaderInt8=VK_FALSE;
        float priority=1;VkDeviceQueueCreateInfo qi{VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};qi.queueFamilyIndex=family;qi.queueCount=1;qi.pQueuePriorities=&priority;
        VkDeviceCreateInfo di{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO};di.queueCreateInfoCount=1;di.pQueueCreateInfos=&qi;di.pNext=&f;
        check(vkCreateDevice(phys,&di,nullptr,&dev),"create device");vkGetDeviceQueue(dev,family,0,&queue);
        VkCommandPoolCreateInfo pi{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};pi.queueFamilyIndex=family;pi.flags=VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        check(vkCreateCommandPool(dev,&pi,nullptr,&pool),"command pool");
        VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};ai.commandPool=pool;ai.level=VK_COMMAND_BUFFER_LEVEL_PRIMARY;ai.commandBufferCount=1;
        check(vkAllocateCommandBuffers(dev,&ai,&cmd),"command buffer");
        VkFenceCreateInfo fi{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};check(vkCreateFence(dev,&fi,nullptr,&fence),"fence");
        VkQueryPoolCreateInfo query{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO};query.queryType=VK_QUERY_TYPE_TIMESTAMP;query.queryCount=2;
        check(vkCreateQueryPool(dev,&query,nullptr,&queries),"timestamp pool");
        std::printf("GPU: %s driver=%u subgroup=%u fp16=%d warp=%d\n",props.deviceName,props.driverVersion,sub.subgroupSize,int(half),int(warp));
    }
    Buffer buffer(VkDeviceSize size,VkBufferUsageFlags usage,VkMemoryPropertyFlags flags){
        buffers.push_back({});auto& b=buffers.back();b.size=size;
        VkBufferCreateInfo bi{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};bi.size=size;bi.usage=usage;bi.sharingMode=VK_SHARING_MODE_EXCLUSIVE;
        check(vkCreateBuffer(dev,&bi,nullptr,&b.buf),"buffer");
        VkMemoryRequirements req{};vkGetBufferMemoryRequirements(dev,b.buf,&req);
        VkMemoryAllocateInfo mi{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};mi.allocationSize=req.size;mi.memoryTypeIndex=type(req.memoryTypeBits,flags);
        check(vkAllocateMemory(dev,&mi,nullptr,&b.mem),"buffer memory");check(vkBindBufferMemory(dev,b.buf,b.mem,0),"bind buffer");return b;
    }
    void begin(){
        check(vkResetCommandBuffer(cmd,0),"reset cmd");
        VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};bi.flags=VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        check(vkBeginCommandBuffer(cmd,&bi),"begin cmd");
    }
    void end(){
        check(vkEndCommandBuffer(cmd),"end cmd");check(vkResetFences(dev,1,&fence),"reset fence");
        VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};si.commandBufferCount=1;si.pCommandBuffers=&cmd;
        check(vkQueueSubmit(queue,1,&si,fence),"submit");
        check(vkWaitForFences(dev,1,&fence,VK_TRUE,UINT64_MAX),"wait fence");
    }
    void input(uint32_t w,uint32_t h){
        VkFormatProperties fp{};vkGetPhysicalDeviceFormatProperties(phys,VK_FORMAT_R8G8B8A8_SRGB,&fp);
        if(!(fp.optimalTilingFeatures&VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_LINEAR_BIT))throw std::runtime_error("sRGB linear sampling unsupported");
        auto upload=buffer(uint64_t(w)*h*4,VK_BUFFER_USAGE_TRANSFER_SRC_BIT,VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT|VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        void* ptr=nullptr;check(vkMapMemory(dev,upload.mem,0,upload.size,0,&ptr),"map upload");
        auto* pixels=static_cast<uint8_t*>(ptr);
        for(uint32_t y=0;y<h;++y)for(uint32_t x=0;x<w;++x){
            size_t k=(size_t(y)*w+x)*4;
            pixels[k]=uint8_t((x*17+y*3)^(x>>3));pixels[k+1]=uint8_t(x*5+y*11);
            pixels[k+2]=uint8_t((x^y)*13);pixels[k+3]=255;
        }
        vkUnmapMemory(dev,upload.mem);
        VkImageCreateInfo ii{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};ii.imageType=VK_IMAGE_TYPE_2D;ii.format=VK_FORMAT_R8G8B8A8_SRGB;ii.extent={w,h,1};ii.mipLevels=1;ii.arrayLayers=1;ii.samples=VK_SAMPLE_COUNT_1_BIT;ii.tiling=VK_IMAGE_TILING_OPTIMAL;ii.usage=VK_IMAGE_USAGE_TRANSFER_DST_BIT|VK_IMAGE_USAGE_SAMPLED_BIT;ii.sharingMode=VK_SHARING_MODE_EXCLUSIVE;
        check(vkCreateImage(dev,&ii,nullptr,&image),"input image");
        VkMemoryRequirements req{};vkGetImageMemoryRequirements(dev,image,&req);
        VkMemoryAllocateInfo mi{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};mi.allocationSize=req.size;mi.memoryTypeIndex=type(req.memoryTypeBits,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        check(vkAllocateMemory(dev,&mi,nullptr,&imem),"image memory");check(vkBindImageMemory(dev,image,imem,0),"bind image");
        begin();
        VkImageMemoryBarrier ib{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};ib.image=image;ib.srcQueueFamilyIndex=ib.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;ib.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};ib.oldLayout=VK_IMAGE_LAYOUT_UNDEFINED;ib.newLayout=VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;ib.dstAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,0,0,nullptr,0,nullptr,1,&ib);
        VkBufferImageCopy copy{};copy.imageSubresource={VK_IMAGE_ASPECT_COLOR_BIT,0,0,1};copy.imageExtent={w,h,1};
        vkCmdCopyBufferToImage(cmd,upload.buf,image,VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,1,&copy);
        ib.oldLayout=VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;ib.newLayout=VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;ib.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;ib.dstAccessMask=VK_ACCESS_SHADER_READ_BIT;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,0,nullptr,0,nullptr,1,&ib);end();
        VkImageViewCreateInfo vi{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};vi.image=image;vi.viewType=VK_IMAGE_VIEW_TYPE_2D;vi.format=ii.format;vi.subresourceRange=ib.subresourceRange;
        check(vkCreateImageView(dev,&vi,nullptr,&view),"image view");
        VkSamplerCreateInfo si{VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO};si.magFilter=si.minFilter=VK_FILTER_LINEAR;si.mipmapMode=VK_SAMPLER_MIPMAP_MODE_NEAREST;si.addressModeU=si.addressModeV=si.addressModeW=VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        check(vkCreateSampler(dev,&si,nullptr,&sampler),"sampler");
    }
    void descriptors(Buffer out,Buffer axis){
        VkDescriptorSetLayoutBinding bindings[3]{{0,VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,4,VK_SHADER_STAGE_COMPUTE_BIT,nullptr},{1,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr},{2,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr}};
        VkDescriptorSetLayoutCreateInfo li{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};li.bindingCount=3;li.pBindings=bindings;check(vkCreateDescriptorSetLayout(dev,&li,nullptr,&dsl),"descriptor layout");
        VkDescriptorPoolSize ps[2]{{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,8},{VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,4}};
        VkDescriptorPoolCreateInfo pi{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};pi.maxSets=2;pi.poolSizeCount=2;pi.pPoolSizes=ps;check(vkCreateDescriptorPool(dev,&pi,nullptr,&dpool),"descriptor pool");
        VkDescriptorSetLayout layouts[2]{dsl,dsl};VkDescriptorSetAllocateInfo ai{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};ai.descriptorPool=dpool;ai.descriptorSetCount=2;ai.pSetLayouts=layouts;check(vkAllocateDescriptorSets(dev,&ai,sets),"descriptor sets");
        VkDescriptorImageInfo images[4]{};for(auto& i:images)i={sampler,view,VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
        for(unsigned eye=0;eye<2;++eye){
            VkDescriptorBufferInfo o{out.buf,0,out.size},a{axis.buf,eye*pico_nv12::kAxisBytes,pico_nv12::kAxisBytes};
            VkWriteDescriptorSet wr[3]{};
            for(unsigned i=0;i<3;++i){wr[i].sType=VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;wr[i].dstSet=sets[eye];wr[i].dstBinding=i;wr[i].descriptorCount=i?1:4;wr[i].descriptorType=i?VK_DESCRIPTOR_TYPE_STORAGE_BUFFER:VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;}
            wr[0].pImageInfo=images;wr[1].pBufferInfo=&o;wr[2].pBufferInfo=&a;vkUpdateDescriptorSets(dev,3,wr,0,nullptr);
        }
        VkPushConstantRange range{VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(Push)};
        VkPipelineLayoutCreateInfo l{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};l.setLayoutCount=1;l.pSetLayouts=&dsl;l.pushConstantRangeCount=1;l.pPushConstantRanges=&range;check(vkCreatePipelineLayout(dev,&l,nullptr,&layout),"pipeline layout");
    }
    VkPipeline pipeline(const uint32_t* code,size_t size,int mode,bool lut=false,bool merge=false){
        // LUT access, axis tables and sampling quality are push constants.
        // Reuse only when the module and all specialization inputs match.
        for(const auto& p:compute_pipelines)
            if(p.code==code&&p.size==size&&p.mode==mode&&p.lut==lut&&p.merge==merge)
                return p.handle;
        VkShaderModuleCreateInfo sm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};sm.pCode=code;sm.codeSize=size;VkShaderModule module{};check(vkCreateShaderModule(dev,&sm,nullptr,&module),"shader module");
        uint32_t data[3]{1u,uint32_t(mode),uint32_t(merge)};VkSpecializationMapEntry entries[3]{{0,0,4},{1,4,4},{2,8,4}};VkSpecializationInfo spec{3,entries,sizeof(data),data};
        VkComputePipelineCreateInfo ci{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};ci.stage.sType=VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;ci.stage.stage=VK_SHADER_STAGE_COMPUTE_BIT;ci.stage.module=module;ci.stage.pName="main";ci.stage.pSpecializationInfo=lut?nullptr:&spec;ci.layout=layout;
        VkPipeline p{};VkResult rc=vkCreateComputePipelines(dev,VK_NULL_HANDLE,1,&ci,nullptr,&p);vkDestroyShaderModule(dev,module,nullptr);if(p)compute_pipelines.push_back({code,size,mode,lut,merge,p});check(rc,"compute pipeline");return p;
    }
    double dispatch(VkPipeline p,VkPipeline lut,Push pc,uint32_t tilew,uint32_t tileh,uint32_t eye_words,Buffer axis,bool timing,Buffer clear_out={}){
        begin();
        if(clear_out.buf){
            // Do not let a missing write inherit the previous variant's readback.
            vkCmdFillBuffer(cmd,clear_out.buf,0,clear_out.size,0xa5a5a5a5u);
            VkBufferMemoryBarrier bar{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
            bar.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;bar.dstAccessMask=VK_ACCESS_SHADER_WRITE_BIT;
            bar.srcQueueFamilyIndex=bar.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;
            bar.buffer=clear_out.buf;bar.size=clear_out.size;
            vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,0,nullptr,1,&bar,0,nullptr);
        }
        if(timing){vkCmdResetQueryPool(cmd,queries,0,2);vkCmdWriteTimestamp(cmd,VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,queries,0);}
        for(unsigned eye=0;eye<2;++eye){
            pc.base_words=eye*eye_words;pc.gaze[0]=eye?0.52f:0.48f;
            vkCmdBindDescriptorSets(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,layout,0,1,&sets[eye],0,nullptr);
            vkCmdPushConstants(cmd,layout,VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(pc),&pc);
            if(lut){
                VkBufferMemoryBarrier bar{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};bar.srcQueueFamilyIndex=bar.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;bar.buffer=axis.buf;bar.offset=eye*pico_nv12::kAxisBytes;bar.size=pico_nv12::kAxisBytes;bar.srcAccessMask=VK_ACCESS_SHADER_READ_BIT|VK_ACCESS_SHADER_WRITE_BIT;bar.dstAccessMask=VK_ACCESS_SHADER_WRITE_BIT;
                vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,0,nullptr,1,&bar,0,nullptr);
                vkCmdBindPipeline(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,lut);vkCmdDispatch(cmd,(pc.width+pc.height+63)/64,1,1);
                bar.srcAccessMask=VK_ACCESS_SHADER_WRITE_BIT;bar.dstAccessMask=VK_ACCESS_SHADER_READ_BIT;
                vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,0,nullptr,1,&bar,0,nullptr);
            }
            vkCmdBindPipeline(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,p);
            vkCmdDispatch(cmd,(pc.width+tilew-1)/tilew,(pc.height+tileh-1)/tileh,1);
        }
        if(timing)vkCmdWriteTimestamp(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,queries,1);
        end();if(!timing)return 0;
        uint64_t ticks[2]{};check(vkGetQueryPoolResults(dev,queries,0,2,sizeof(ticks),ticks,sizeof(uint64_t),VK_QUERY_RESULT_64_BIT),"timestamps");
        return pico_nv12::TimestampMicros(ticks[0],ticks[1],bits,props.limits.timestampPeriod);
    }
    std::vector<uint8_t> read(Buffer out,Buffer host){
        begin();VkBufferMemoryBarrier bar{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};bar.srcQueueFamilyIndex=bar.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;bar.buffer=out.buf;bar.size=out.size;bar.srcAccessMask=VK_ACCESS_SHADER_WRITE_BIT;bar.dstAccessMask=VK_ACCESS_TRANSFER_READ_BIT;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,0,0,nullptr,1,&bar,0,nullptr);
        VkBufferCopy c{0,0,out.size};vkCmdCopyBuffer(cmd,out.buf,host.buf,1,&c);
        bar.buffer=host.buf;bar.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;bar.dstAccessMask=VK_ACCESS_HOST_READ_BIT;
        vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_HOST_BIT,0,0,nullptr,1,&bar,0,nullptr);end();
        void* ptr=nullptr;check(vkMapMemory(dev,host.mem,0,host.size,0,&ptr),"map readback");std::vector<uint8_t> v(static_cast<uint8_t*>(ptr),static_cast<uint8_t*>(ptr)+host.size);vkUnmapMemory(dev,host.mem);return v;
    }
};
int main(int argc,char** argv){
    try{
        uint32_t w=argc>1?std::stoul(argv[1]):2648,h=argc>2?std::stoul(argv[2]):w;
        unsigned count=argc>3?std::stoul(argv[3]):32,mode=argc>4?std::stoul(argv[4]):0;
        const char* verify_env=std::getenv("PICO_VR_BENCH_VERIFY_ONLY");
        const auto enabled=[](const char* value){return value&&std::strcmp(value,"1")==0;};
        const bool native_only=enabled(std::getenv("PICO_VR_BENCH_NATIVE_ONLY"));
        const bool verify_only=native_only||enabled(verify_env);
        auto nv=pico_nv12::MakeStereoLayout(w,h);
        if(!nv||w>8192||h>8192||!count||count>1000||mode>2)throw std::runtime_error("usage: nv12_bench [even width] [even height] [1..1000 samples] [AADT mode 0..2]");
        Bench b;b.init();b.input(w,h);
        auto out=b.buffer(nv.bytes,VK_BUFFER_USAGE_STORAGE_BUFFER_BIT|VK_BUFFER_USAGE_TRANSFER_SRC_BIT|VK_BUFFER_USAGE_TRANSFER_DST_BIT,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        auto host=b.buffer(nv.bytes,VK_BUFFER_USAGE_TRANSFER_DST_BIT,VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT|VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        auto axis=b.buffer(2*pico_nv12::kAxisBytes,VK_BUFFER_USAGE_STORAGE_BUFFER_BIT,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);b.descriptors(out,axis);
        Push pc{};for(auto& bounds:pc.bounds){bounds[1]=1;bounds[3]=1;}pc.gaze[1]=0.5f;pc.width=w;pc.height=h;pc.pitch=nv.pitch;pc.layers=1;pc.mode=int(mode);pc.large=1;
        struct V{const char* name;const uint32_t* code;size_t bytes;bool wide,half,warp,lut;bool cached=false,merge=false,axis=false;uint32_t quality=0;};
        std::vector<V> variants{
            {"fp32",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0},
            {"fp32-wide",kStreamAadtNv12WideSpv,kStreamAadtNv12WideSpvSize,1,0,0,0},
            {"fp32-warp",kStreamAadtNv12WarpSpv,kStreamAadtNv12WarpSpvSize,0,0,1,0},
            {"fp32-warp-wide",kStreamAadtNv12WarpWideSpv,kStreamAadtNv12WarpWideSpvSize,1,0,1,0},
            {"fp32-lut",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,1},
            {"fp16",kStreamAadtNv12HalfSpv,kStreamAadtNv12HalfSpvSize,0,1,0,0},
            {"fp16-wide",kStreamAadtNv12HalfWideSpv,kStreamAadtNv12HalfWideSpvSize,1,1,0,0},
            {"fp16-warp",kStreamAadtNv12HalfWarpSpv,kStreamAadtNv12HalfWarpSpvSize,0,1,1,0},
            {"fp16-warp-wide",kStreamAadtNv12HalfWarpWideSpv,kStreamAadtNv12HalfWarpWideSpvSize,1,1,1,0}
        };
        if(const char* e=std::getenv("PICO_VR_BENCH_EXTENDED");e&&std::strcmp(e,"1")==0) {
            variants.push_back({"fp32-lut-cached",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,1,1});
            variants.push_back({"fp32-warp-lut-cached",kStreamAadtNv12WarpSpv,kStreamAadtNv12WarpSpvSize,0,0,1,1,1});
            variants.push_back({"fp32-tap-merge",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0,0,1});
            variants.push_back({"fp32-axis",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0,0,0,1});
            variants.push_back({"fp32-q1",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0,0,0,0,1});
            variants.push_back({"fp32-q2",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0,0,0,0,2});
            variants.push_back({"fp32-axis-merge",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0,0,1,1});
        }
        if(native_only) {
            // Keep this check aligned with native-openvr's FP32 shader, centered
            // gaze, default workgroup, no LUT and quality level 2.
            variants={{"fp32-native",kStreamAadtNv12Spv,kStreamAadtNv12SpvSize,0,0,0,0,0,0,0,2}};
            pc.gaze[0]=0.5f;
        }
        auto lut=native_only?VK_NULL_HANDLE:b.pipeline(kStreamAadtNv12LutSpv,kStreamAadtNv12LutSpvSize,int(mode),true);
        std::vector<uint8_t> reference;bool pass=true;
        std::printf("%ux%u stereo mode=%u ",w,h,mode);
        if(verify_only)std::puts("verification only");
        else std::printf("samples=%u\n",count);
        std::puts("variant,median_us,p95_us,max_byte_delta,bytes_over_1,y_rmse,uv_rmse");
        for(const auto& v:variants){
            if((v.half&&!b.half)||(v.warp&&!b.warp))continue;
            auto p=b.pipeline(v.code,v.bytes,int(mode),false,v.merge);pc.lut=v.lut;
            pc.axis=v.axis;pc.quality=v.quality;
            auto run=[&](bool timing,bool build_lut,Buffer clear_out={}){
                return b.dispatch(p,build_lut?lut:VK_NULL_HANDLE,pc,v.wide?64:32,v.wide?8:16,nv.eye_words,axis,timing,clear_out);
            };
            std::vector<double> times;
            if(verify_only) {
                if(v.cached)run(false,true); // Populate the LUT before verifying reuse.
                run(false,v.lut&&!v.cached,out);
            } else {
                for(int i=0;i<4;++i)run(false,v.lut&&(!v.cached||i==0));
                for(unsigned i=0;i<count;++i){
                    double t=run(true,v.lut&&!v.cached);
                    if(t<0)throw std::runtime_error("invalid GPU timestamp");
                    times.push_back(t);
                }
                std::sort(times.begin(),times.end());
            }
            auto bytes=b.read(out,host);
            if(reference.empty())reference=bytes;
            unsigned maxdiff=0;uint64_t over=0,y_squared=0,uv_squared=0;
            unsigned min_y[2]{255,255},max_y[2]{};
            for(unsigned eye=0;eye<2;++eye)for(uint32_t row=0;row<h+h/2;++row)for(uint32_t x=0;x<w;++x){
                auto off=uint64_t(eye)*nv.eye_words*4+uint64_t(row)*nv.pitch+x;
                unsigned diff=unsigned(std::abs(int(bytes[off])-int(reference[off])));
                maxdiff=std::max(maxdiff,diff);over+=diff>1;
                if(row<h){y_squared+=uint64_t(diff)*diff;min_y[eye]=std::min(min_y[eye],unsigned(bytes[off]));max_y[eye]=std::max(max_y[eye],unsigned(bytes[off]));}
                else uv_squared+=uint64_t(diff)*diff;
            }
            if(verify_only)std::printf("%s,,,",v.name);
            else {
                const double median=(times[(count-1)/2]+times[count/2])*0.5;
                std::printf("%s,%.3f,%.3f,",v.name,median,times[(count*95+99)/100-1]);
            }
            const double y_rmse=std::sqrt(double(y_squared)/(2.0*w*h));
            const double uv_rmse=std::sqrt(double(uv_squared)/(double(w)*h));
            std::printf("%u,%llu,%.6f,%.6f\n",maxdiff,static_cast<unsigned long long>(over),y_rmse,uv_rmse);
            // Guard against a trivially constant/unwritten reference. Approximate
            // filters and hardware rounding-sensitive tap merging are reported
            // separately rather than misrepresented as exact equivalence.
            if(max_y[0]<=min_y[0]||max_y[1]<=min_y[1])pass=false;
            if(!v.half&&!v.axis&&!v.quality&&!v.merge&&over)pass=false;
        }
        return pass?0:2;
    }catch(const std::exception& e){std::fprintf(stderr,"nv12_bench: %s\n",e.what());return 1;}
}
