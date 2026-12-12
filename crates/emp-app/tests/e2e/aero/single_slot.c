#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>

int open64(const char *path, int flags, ...)
{
    int (*open_file)(const char *, int, ...) = dlsym(RTLD_NEXT, "open64");
    const char *fixture = getenv("EMP_FIXTURE_MEMINFO");
    char thread[16];
    if (fixture && strcmp(path, "/proc/meminfo") == 0
        && pthread_getname_np(pthread_self(), thread, sizeof(thread)) == 0
        && strcmp(thread, "emp-claude-turn") == 0)
        path = fixture;
    if ((flags & O_CREAT) || (flags & O_TMPFILE) == O_TMPFILE) {
        va_list arguments;
        va_start(arguments, flags);
        int mode = va_arg(arguments, int);
        va_end(arguments);
        return open_file(path, flags, mode);
    }
    return open_file(path, flags);
}
