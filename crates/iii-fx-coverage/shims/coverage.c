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

static void on_usr2(int sig) {
    (void)sig;
    char byte = 1;
    if (write(wake[1], &byte, 1) < 0) {}
}

static void *snapshots(void *arg) {
    (void)arg;
    char byte;
    while (read(wake[0], &byte, 1) == 1) {
        __llvm_profile_write_file();
        __llvm_profile_reset_counters();
        int fd = open(ack, O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (fd >= 0) close(fd);
    }
    return NULL;
}

__attribute__((constructor)) static void iii_fx_coverage_start(void) {
    const char *pids = getenv("III_FX_COVERAGE_PIDS");
    if (!pids || !__llvm_profile_write_file || !__llvm_profile_reset_counters || pipe(wake) != 0) return;
    char pid[4096];
    snprintf(pid, sizeof pid, "%.4000s/%d", pids, (int)getpid());
    snprintf(ack, sizeof ack, "%.4090s.ack", pid);
    mkdir(pids, 0755);
    int fd = open(pid, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) close(fd);
    pthread_t thread;
    pthread_create(&thread, NULL, snapshots, NULL);
    pthread_detach(thread);
    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_handler = on_usr2;
    sigaction(SIGUSR2, &action, NULL);
}
