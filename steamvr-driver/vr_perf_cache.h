#pragma once
#include <algorithm>
#include <array>
#include <cerrno>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <string>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>
namespace pico_nv12 {
inline uint64_t CacheHash(const void* data,size_t size,uint64_t seed=14695981039346656037ull) {
    const auto* p=static_cast<const unsigned char*>(data);
    while(size--) {seed^=*p++;seed*=1099511628211ull;}
    return seed;
}
inline std::vector<uint8_t> ReadCache(const std::string& path,size_t limit) {
    if(path.empty())return {};
    int fd=::open(path.c_str(),O_RDONLY|O_CLOEXEC|O_NOFOLLOW|O_NONBLOCK);
    if(fd<0)return {};
    struct stat st{};
    if(::fstat(fd,&st)!=0 || !S_ISREG(st.st_mode) || st.st_size<=0 ||
       static_cast<uint64_t>(st.st_size)>limit){::close(fd);return {};}
    std::vector<uint8_t> bytes(static_cast<size_t>(st.st_size));
    size_t off=0;
    while(off<bytes.size()){
        ssize_t n=::read(fd,bytes.data()+off,bytes.size()-off);
        if(n<0&&errno==EINTR)continue;
        if(n<=0){bytes.clear();break;}
        off+=static_cast<size_t>(n);
    }
    ::close(fd);return bytes;
}
inline bool WriteCache(const std::string& path,const void* data,size_t size) {
    if(path.empty()||!size)return false;
    std::string tmp=path+".XXXXXX";
    int fd=::mkstemp(tmp.data());
    if(fd<0)return false;
    const auto* p=static_cast<const uint8_t*>(data);size_t off=0;
    while(off<size){
        ssize_t n=::write(fd,p+off,size-off);
        if(n<0&&errno==EINTR)continue;
        if(n<=0)break;
        off+=static_cast<size_t>(n);
    }
    bool ok=off==size;
    if(::close(fd)!=0)ok=false;
    if(ok)ok=::rename(tmp.c_str(),path.c_str())==0;
    if(!ok)::unlink(tmp.c_str());
    return ok;
}
struct TuneRecord {uint64_t key=0; double primary=0,alternate=0; uint32_t choice=0,reserved=0;};
static_assert(sizeof(TuneRecord)==32);
class TuneCache {
public:
    static constexpr size_t kMax=64;
    void Load(const std::string& path,uint64_t fingerprint){
        records_.clear();dirty_=false;fingerprint_=fingerprint;path_=path;
        auto bytes=ReadCache(path,16+kMax*sizeof(TuneRecord));
        if(bytes.size()<16||(bytes.size()-16)%sizeof(TuneRecord))return;
        uint64_t magic=0,id=0;
        std::memcpy(&magic,bytes.data(),8);std::memcpy(&id,bytes.data()+8,8);
        if(magic!=kMagic||id!=fingerprint_)return;
        for(size_t off=16;off<bytes.size();off+=sizeof(TuneRecord)){
            TuneRecord r{};std::memcpy(&r,bytes.data()+off,sizeof(r));
            if(Valid(r))records_.push_back(r);
        }
    }
    bool Find(uint64_t key,TuneRecord& out)const{
        for(auto it=records_.rbegin();it!=records_.rend();++it)
            if(it->key==key){out=*it;return true;}
        return false;
    }
    void Store(TuneRecord r){
        if(!Valid(r))return;
        records_.erase(std::remove_if(records_.begin(),records_.end(),[&](const auto& v){return v.key==r.key;}),records_.end());
        if(records_.size()>=kMax)records_.erase(records_.begin());
        records_.push_back(r);dirty_=true;
    }
    bool Save(){
        if(!dirty_)return true;
        std::vector<uint8_t> bytes(16+records_.size()*sizeof(TuneRecord));
        std::memcpy(bytes.data(),&kMagic,8);std::memcpy(bytes.data()+8,&fingerprint_,8);
        std::memcpy(bytes.data()+16,records_.data(),records_.size()*sizeof(TuneRecord));
        if(!WriteCache(path_,bytes.data(),bytes.size()))return false;
        dirty_=false;return true;
    }
private:
    static bool Valid(const TuneRecord& r){
        return r.choice<=1 && r.reserved==0 && std::isfinite(r.primary)&&std::isfinite(r.alternate)&&
            r.primary>0&&r.alternate>0&&r.primary<=1e6&&r.alternate<=1e6&&
            r.choice==unsigned(r.alternate<r.primary*.95);
    }
    static constexpr uint64_t kMagic=0x5049434f54554e32ull;
    std::vector<TuneRecord> records_;
    std::string path_;
    uint64_t fingerprint_=0;
    bool dirty_=false;
};
}
