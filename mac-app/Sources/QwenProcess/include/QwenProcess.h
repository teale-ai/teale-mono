#pragma once
#include <stdint.h>
#include <sys/types.h>

int qwen_open_channel(int fds[2]);
int64_t qwen_physical_footprint(pid_t pid);
