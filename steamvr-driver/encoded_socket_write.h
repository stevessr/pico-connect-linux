#pragma once
#include <cerrno>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <poll.h>
#include <sys/socket.h>
#include <sys/uio.h>

namespace pico_nv12 {
// Scatter/gather write with an absolute deadline across partial writes and EINTR.
// Caller must close the stream on failure (a partial packet cannot be resumed).
inline bool SendVectors(int fd, iovec* v, size_t count, int budget_ms) {
    const auto deadline=std::chrono::steady_clock::now()+std::chrono::milliseconds(budget_ms);
    while(count) {
        while(count && v->iov_len==0){++v;--count;}
        if(!count)return true;
        if(std::chrono::steady_clock::now()>=deadline)return false;
        msghdr msg{};
        msg.msg_iov=v;msg.msg_iovlen=count;
        const ssize_t n=::sendmsg(fd,&msg,MSG_NOSIGNAL|MSG_DONTWAIT);
        if(n>0){
            size_t sent=static_cast<size_t>(n);
            while(count && sent>=v->iov_len){sent-=v->iov_len;++v;--count;}
            if(count && sent){v->iov_base=static_cast<char*>(v->iov_base)+sent;v->iov_len-=sent;}
            continue;
        }
        if(n==0)return false;
        if(errno==EINTR)continue;
        if(errno!=EAGAIN && errno!=EWOULDBLOCK)return false;
        const auto left=std::chrono::ceil<std::chrono::milliseconds>(deadline-std::chrono::steady_clock::now()).count();
        if(left<=0)return false;
        pollfd p{fd,POLLOUT,0};
        const int rc=::poll(&p,1,static_cast<int>(left));
        if(rc<0 && errno==EINTR)continue;
        if(rc<=0 || (p.revents&(POLLERR|POLLHUP|POLLNVAL)))return false;
    }
    return true;
}
} // namespace pico_nv12
