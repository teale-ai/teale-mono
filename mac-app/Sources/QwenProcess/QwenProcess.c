#include "QwenProcess.h"
#include <fcntl.h>
#include <libproc.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>

int qwen_open_channel(int fds[2]) {
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fds) != 0) return -1;
    int enabled = 1;
    for (int i = 0; i < 2; i++) {
        if (fcntl(fds[i], F_SETFD, FD_CLOEXEC) < 0 ||
            setsockopt(fds[i], SOL_SOCKET, SO_NOSIGPIPE, &enabled, sizeof(enabled)) != 0) {
            close(fds[0]);
            close(fds[1]);
            return -1;
        }
    }
    return 0;
}

int64_t qwen_physical_footprint(pid_t pid) {
    struct rusage_info_v2 info;
    if (proc_pid_rusage(pid, RUSAGE_INFO_V2, (rusage_info_t *)&info) != 0) return -1;
    return (int64_t)info.ri_phys_footprint;
}
