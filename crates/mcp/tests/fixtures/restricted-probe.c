// Static guest for executes_only_verified_bytes_without_host_access.
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void) {
    struct rlimit cpu = {0}, memory = {0};
    if (getrlimit(RLIMIT_CPU, &cpu) || getrlimit(RLIMIT_AS, &memory))
        return 1;
    if (cpu.rlim_max > 60 || memory.rlim_max > 512 * 1024 * 1024)
        return 2;
    if (getenv("HOME") || getenv("PATH") || !access("/etc/passwd", F_OK) ||
        !access("/proc", F_OK) || !access("/workspace", F_OK) || !access("/", W_OK))
        return 3;
    if (socket(AF_INET, SOCK_STREAM, 0) >= 0 || fork() >= 0)
        return 4;
    puts("isolated");
    return 0;
}
