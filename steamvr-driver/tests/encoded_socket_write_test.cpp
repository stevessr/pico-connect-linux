#include "../encoded_socket_write.h"
#include <array>
#include <cassert>
#include <cstring>
#include <thread>
#include <unistd.h>
#include <vector>
int main(){
    int fd[2];assert(::socketpair(AF_UNIX,SOCK_STREAM,0,fd)==0);
    int small=4096;assert(::setsockopt(fd[0],SOL_SOCKET,SO_SNDBUF,&small,sizeof(small))==0);
    std::vector<char> a(128*1024,'a'),b(64*1024,'b'),got(a.size()+b.size());
    std::thread reader([&]{size_t off=0;while(off<got.size()){ssize_t n=::read(fd[1],got.data()+off,got.size()-off);assert(n>0);off+=size_t(n);}});
    iovec vec[3]{{a.data(),a.size()},{nullptr,0},{b.data(),b.size()}};
    assert(pico_nv12::SendVectors(fd[0],vec,3,2000));reader.join();
    assert(std::memcmp(got.data(),a.data(),a.size())==0);
    assert(std::memcmp(got.data()+a.size(),b.data(),b.size())==0);
    // No reader: bounded timeout, including partial writes.
    iovec stalled{a.data(),a.size()};
    auto start=std::chrono::steady_clock::now();
    assert(!pico_nv12::SendVectors(fd[0],&stalled,1,8));
    assert(std::chrono::steady_clock::now()-start<std::chrono::seconds(1));
    ::close(fd[1]);
    iovec closed{a.data(),a.size()};
    assert(!pico_nv12::SendVectors(fd[0],&closed,1,8));
    ::close(fd[0]);
}
