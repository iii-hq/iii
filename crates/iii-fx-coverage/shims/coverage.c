#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sys/stat.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern int __llvm_profile_write_file(void) __attribute__((weak));
extern void __llvm_profile_reset_counters(void) __attribute__((weak));

static int wake[2];
static char ack[4200];
static char fail[4200];

static void on_usr2(int sig) {
    (void)sig;
    int saved = errno;
    char byte = 1;
    if (write(wake[1], &byte, 1) < 0) {}
    errno = saved;
}

static void touch(const char *path, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return;
    if (text && write(fd, text, strlen(text)) < 0) {}
    close(fd);
}

static void *snapshots(void *arg) {
    (void)arg;
    char byte;
    for (;;) {
        ssize_t got = read(wake[0], &byte, 1);
        /* SIGUSR2 can land on this thread: its handler has no SA_RESTART. */
        if (got < 0 && errno == EINTR) continue;
        if (got != 1) break;
        /* Reset the counters only when they are on disk. A failed write keeps
           them for the next snapshot, and writes <pid>.fail for this one. */
        if (__llvm_profile_write_file() == 0) {
            __llvm_profile_reset_counters();
            touch(ack, NULL);
        } else {
            touch(fail, "cannot write the LLVM profile");
        }
    }
    return NULL;
}

__attribute__((constructor)) static void iii_fx_coverage_start(void) {
    const char *pids = getenv("III_FX_COVERAGE_PIDS");
    if (!pids || !__llvm_profile_write_file || !__llvm_profile_reset_counters || pipe(wake) != 0) return;
    char pid[4096];
    snprintf(pid, sizeof pid, "%.4000s/%d", pids, (int)getpid());
    snprintf(ack, sizeof ack, "%.4090s.ack", pid);
    snprintf(fail, sizeof fail, "%.4090s.fail", pid);
    mkdir(pids, 0755);
    touch(pid, NULL);
    pthread_t thread;
    pthread_create(&thread, NULL, snapshots, NULL);
    pthread_detach(thread);
    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_handler = on_usr2;
    sigaction(SIGUSR2, &action, NULL);
}
