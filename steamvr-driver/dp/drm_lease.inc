// Included inside namespace pico_dp in dp_direct_output.h.
// Minimal zero-dependency Wayland `wp_drm_lease_v1` wire client (supports KWin 6 / wlroots
// without linking libwayland-client, safe inside SteamVR's bubblewrap container).
struct WaylandLeaseResult {
    int wl_fd = -1;       // Must remain open while lease is active
    int lease_fd = -1;    // Leased DRM master fd for vkGetDrmDisplayEXT / vkAcquireDrmDisplayEXT
    uint32_t drm_connector_id = 0;
    std::string connector_name;
};

class WaylandDrmLeaseClient {
public:
    static bool TryAcquire(WaylandLeaseResult& out) {
        const char* runtime_dir = std::getenv("XDG_RUNTIME_DIR");
        const char* wl_disp = std::getenv("WAYLAND_DISPLAY");
        if (!runtime_dir || !wl_disp || !*wl_disp) return false;

        std::string sock_path = (wl_disp[0] == '/')
                                    ? std::string(wl_disp)
                                    : (std::string(runtime_dir) + "/" + wl_disp);
        int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (fd < 0) return false;

        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        if (sock_path.size() >= sizeof(addr.sun_path)) {
            ::close(fd);
            return false;
        }
        std::strncpy(addr.sun_path, sock_path.c_str(), sizeof(addr.sun_path) - 1);
        if (::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
            ::close(fd);
            return false;
        }
        timeval tv{0, 200000}; // 200ms timeout so vrcompositor Present() never stalls
        ::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        ::setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

        auto send_msg = [fd](uint32_t obj, uint16_t op, const std::vector<uint32_t>& words) {
            std::vector<uint32_t> pkt(2 + words.size());
            pkt[0] = obj;
            uint32_t sz = static_cast<uint32_t>(pkt.size() * 4);
            pkt[1] = (sz << 16u) | static_cast<uint32_t>(op);
            for (size_t i = 0; i < words.size(); ++i) pkt[2 + i] = words[i];
            return ::send(fd, pkt.data(), pkt.size() * 4, MSG_NOSIGNAL) ==
                   static_cast<ssize_t>(pkt.size() * 4);
        };
        auto pack_str = [](std::vector<uint32_t>& dst, const char* s) {
            uint32_t len = static_cast<uint32_t>(std::strlen(s)) + 1;
            dst.push_back(len);
            size_t nwords = (len + 3) / 4;
            size_t base = dst.size();
            dst.resize(base + nwords, 0);
            std::memcpy(&dst[base], s, len);
        };

        std::vector<uint8_t> rx_buf;
        std::vector<int> rx_fds;
        auto pump = [&]() -> bool {
            uint8_t tmp[4096];
            char cbuf[CMSG_SPACE(sizeof(int) * 8)]{};
            iovec iov{tmp, sizeof(tmp)};
            msghdr msg{};
            msg.msg_iov = &iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf;
            msg.msg_controllen = sizeof(cbuf);
            ssize_t n = ::recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
            if (n <= 0) return false;
            rx_buf.insert(rx_buf.end(), tmp, tmp + n);
            for (cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
                if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
                    size_t nfds = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                    const int* fds = reinterpret_cast<const int*>(CMSG_DATA(c));
                    for (size_t i = 0; i < nfds; ++i) rx_fds.push_back(fds[i]);
                }
            }
            return true;
        };

        auto pop_fd = [&]() -> int {
            if (rx_fds.empty()) return -1;
            int f = rx_fds.front();
            rx_fds.erase(rx_fds.begin());
            return f;
        };
        auto close_unused_fds = [&]() {
            for (int f : rx_fds) {
                if (f >= 0) ::close(f);
            }
            rx_fds.clear();
        };

        // Roundtrip 1: wl_display(1).get_registry(op=1, new_id=2) + sync(op=0, new_id=3)
        if (!send_msg(1, 1, {2}) || !send_msg(1, 0, {3})) {
            ::close(fd);
            return false;
        }

        std::vector<std::pair<uint32_t, uint32_t>> lease_dev_globals;
        bool sync_done = false;
        bool proto_error = false;
        auto read_until_sync = [&](uint32_t sync_id, auto&& handler) -> bool {
            sync_done = false;
            proto_error = false;
            while (!sync_done && !proto_error) {
                while (rx_buf.size() >= 8) {
                    uint32_t obj = 0, hdr = 0;
                    std::memcpy(&obj, rx_buf.data(), 4);
                    std::memcpy(&hdr, rx_buf.data() + 4, 4);
                    uint16_t op = static_cast<uint16_t>(hdr & 0xffffu);
                    uint16_t sz = static_cast<uint16_t>(hdr >> 16u);
                    if (sz < 8 || (sz & 3u) != 0) return false;
                    if (rx_buf.size() < sz) break;
                    const uint8_t* body = rx_buf.data() + 8;
                    size_t body_sz = sz - 8;
                    if (obj == 1 && op == 0) {
                        proto_error = true; // wl_display::error
                        return false;
                    }
                    if (obj == sync_id && op == 0) {
                        sync_done = true;
                    } else {
                        handler(obj, op, body, body_sz);
                    }
                    rx_buf.erase(rx_buf.begin(), rx_buf.begin() + sz);
                }
                if (!sync_done && !proto_error && !pump()) return false;
            }
            return sync_done && !proto_error;
        };

        auto read_wl_str = [](const uint8_t* p, size_t len, size_t& off) -> std::string {
            if (off + 4 > len) return {};
            uint32_t slen = 0;
            std::memcpy(&slen, p + off, 4);
            off += 4;
            if (slen == 0 || off + slen > len) return {};
            std::string s(reinterpret_cast<const char*>(p + off), slen - 1);
            off += (slen + 3u) & ~3u;
            return s;
        };

        if (!read_until_sync(3, [&](uint32_t obj, uint16_t op, const uint8_t* b, size_t n) {
                if (obj == 2 && op == 0 && n >= 12) {
                    uint32_t name = 0;
                    std::memcpy(&name, b, 4);
                    size_t off = 4;
                    std::string iface = read_wl_str(b, n, off);
                    if (iface == "wp_drm_lease_device_v1" && off + 4 <= n) {
                        uint32_t ver = 1;
                        std::memcpy(&ver, b + off, 4);
                        lease_dev_globals.emplace_back(name, std::min(ver, 1u));
                    }
                }
            }) ||
            lease_dev_globals.empty()) {
            DpLog("[pico_dp] Wayland lease: no wp_drm_lease_device_v1 globals advertised (sock=%s)\n",
                  sock_path.c_str());
            close_unused_fds();
            ::close(fd);
            return false;
        }

        // Bind ALL wp_drm_lease_device_v1 globals (multi-GPU / hybrid systems expose one per card)
        uint32_t next_id = 4;
        std::vector<uint32_t> dev_obj_ids;
        for (const auto& [gname, gver] : lease_dev_globals) {
            uint32_t dev_id = next_id++;
            std::vector<uint32_t> bind_args = {gname};
            pack_str(bind_args, "wp_drm_lease_device_v1");
            bind_args.push_back(gver);
            bind_args.push_back(dev_id);
            if (!send_msg(2, 0, bind_args)) {
                close_unused_fds();
                ::close(fd);
                return false;
            }
            dev_obj_ids.push_back(dev_id);
        }
        uint32_t sync2_id = next_id++;
        if (!send_msg(1, 0, {sync2_id})) {
            close_unused_fds();
            ::close(fd);
            return false;
        }

        struct ConnInfo {
            uint32_t obj_id = 0;
            uint32_t dev_obj_id = 0;
            uint32_t drm_conn_id = 0;
            std::string name;
            std::string desc;
        };
        std::unordered_map<uint32_t, ConnInfo> conns;

        auto is_dev_obj = [&](uint32_t obj) {
            return std::find(dev_obj_ids.begin(), dev_obj_ids.end(), obj) != dev_obj_ids.end();
        };

        if (!read_until_sync(sync2_id, [&](uint32_t obj, uint16_t op, const uint8_t* b, size_t n) {
                if (is_dev_obj(obj)) {
                    if (op == 0) {
                        int dfd = pop_fd();
                        if (dfd >= 0) ::close(dfd);
                    } else if (op == 1 && n >= 4) {
                        uint32_t cid = 0;
                        std::memcpy(&cid, b, 4);
                        conns[cid] = ConnInfo{cid, obj, 0, {}, {}};
                    }
                } else {
                    auto it = conns.find(obj);
                    if (it != conns.end()) {
                        size_t off = 0;
                        if (op == 0) {
                            it->second.name = read_wl_str(b, n, off);
                        } else if (op == 1) {
                            it->second.desc = read_wl_str(b, n, off);
                        } else if (op == 2 && n >= 4) {
                            std::memcpy(&it->second.drm_conn_id, b, 4);
                        } else if (op == 4) {
                            // wp_drm_lease_connector_v1::withdrawn
                            conns.erase(it);
                        }
                    }
                }
            })) {
            close_unused_fds();
            ::close(fd);
            return false;
        }

        // Select matching PICO connector (strictly honor PICO_DP_CONNECTOR if set)
        DpLog("[pico_dp] Wayland lease: %zu device(s), %zu leasable connector(s)\n",
              lease_dev_globals.size(), conns.size());
        for (const auto& [id, c] : conns) {
            DpLog("[pico_dp]   leasable connector: name='%s' desc='%s' drm_id=%u\n",
                  c.name.c_str(), c.desc.c_str(), c.drm_conn_id);
        }
        const char* env_conn = std::getenv("PICO_DP_CONNECTOR");
        const ConnInfo* chosen = nullptr;
        for (const auto& [id, c] : conns) {
            if (c.drm_conn_id == 0) continue;
            if (env_conn && *env_conn) {
                if (c.name.find(env_conn) != std::string::npos ||
                    c.desc.find(env_conn) != std::string::npos) {
                    chosen = &c;
                    break;
                }
                continue;
            }
            if (c.desc.find("PICO") != std::string::npos ||
                c.desc.find("PIR") != std::string::npos ||
                c.desc.find("Space") != std::string::npos ||
                c.desc.find("Swan") != std::string::npos ||
                SysfsConnectorMatchesPico(c.name)) {
                chosen = &c;
                break;
            }
        }
        if (!chosen && (!env_conn || !*env_conn) && conns.size() == 1 &&
            conns.begin()->second.drm_conn_id != 0) {
            chosen = &conns.begin()->second;
        }
        if (!chosen) {
            DpLog("[pico_dp] Wayland lease: no matching PICO connector found (hint: check DRM non-desktop property or PICO_DP_CONNECTOR)\n");
            close_unused_fds();
            ::close(fd);
            return false;
        }

        // Roundtrip 3: create_lease_request -> request_connector -> submit -> sync
        uint32_t req_id = next_id++;
        uint32_t lease_id = next_id++;
        uint32_t sync3_id = next_id++;
        if (!send_msg(chosen->dev_obj_id, 0, {req_id}) ||
            !send_msg(req_id, 0, {chosen->obj_id}) ||
            !send_msg(req_id, 1, {lease_id}) ||
            !send_msg(1, 0, {sync3_id})) {
            close_unused_fds();
            ::close(fd);
            return false;
        }

        int leased_fd = -1;
        bool lease_finished = false;
        bool sync3_ok = read_until_sync(sync3_id, [&](uint32_t obj, uint16_t op, const uint8_t*, size_t) {
            if (obj == lease_id && op == 0) {
                int lf = pop_fd();
                if (leased_fd >= 0) ::close(leased_fd);
                leased_fd = lf;
            } else if (obj == lease_id && op == 1) {
                lease_finished = true;
            } else if (is_dev_obj(obj) && op == 0) {
                // Pop & discard any late drm_fd event so rx_fds stays aligned
                int dfd = pop_fd();
                if (dfd >= 0) ::close(dfd);
            }
        });
        close_unused_fds();

        if (!sync3_ok || lease_finished || leased_fd < 0) {
            if (leased_fd >= 0) ::close(leased_fd);
            ::close(fd);
            return false;
        }
        out.wl_fd = fd;
        out.lease_fd = leased_fd;
        out.drm_connector_id = chosen->drm_conn_id;
        out.connector_name = chosen->name;
        return true;
    }
};
