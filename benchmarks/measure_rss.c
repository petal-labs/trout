/*
 * measure_rss: run a command and report its true peak RSS.
 *
 * Usage: measure_rss <stats-file> <cmd> [args...]
 *
 * Why this exists: on Linux a forked child inherits the parent's RSS
 * high-water mark, so ru_maxrss measured from the Python harness is floored
 * at Python's own ~18 MB for every benchmark. This launcher is tiny, so the
 * inherited floor is negligible.
 *
 * Writes "<exit_code> <elapsed_ns> <maxrss_kib>\n" to <stats-file> and exits
 * with the child's exit code (128 + signal if killed). Usage or spawn
 * failures exit 127 without writing a stats file.
 */
#include <errno.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>

extern char **environ;

static long long now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

int main(int argc, char **argv) {
    pid_t pid;
    int status = 0, code, err;
    struct rusage ru;
    long long t0, elapsed;
    long maxrss;
    FILE *f;

    if (argc < 3) {
        fprintf(stderr, "usage: measure_rss <stats-file> <cmd> [args...]\n");
        return 127;
    }
    t0 = now_ns();
    err = posix_spawnp(&pid, argv[2], NULL, NULL, argv + 2, environ);
    if (err != 0) {
        fprintf(stderr, "measure_rss: cannot run %s: %s\n", argv[2], strerror(err));
        return 127;
    }
    while (wait4(pid, &status, 0, &ru) < 0) {
        if (errno != EINTR) {
            fprintf(stderr, "measure_rss: wait4: %s\n", strerror(errno));
            return 127;
        }
    }
    elapsed = now_ns() - t0;
    code = WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
#ifdef __APPLE__
    maxrss = (long)(ru.ru_maxrss / 1024);
#else
    maxrss = (long)ru.ru_maxrss;
#endif
    f = fopen(argv[1], "w");
    if (f == NULL || fprintf(f, "%d %lld %ld\n", code, elapsed, maxrss) < 0 || fclose(f) != 0) {
        fprintf(stderr, "measure_rss: cannot write %s\n", argv[1]);
        return 127;
    }
    return code;
}
