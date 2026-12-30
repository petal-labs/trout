/* Windows sibling of measure_rss.c. Python passes a single CRT-quoted
 * command line so CreateProcessW can start the program without a shell. */
#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#include <windows.h>
#include <psapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

static unsigned long long micros(FILETIME t) {
    ULARGE_INTEGER ticks;
    ticks.LowPart = t.dwLowDateTime;
    ticks.HighPart = t.dwHighDateTime;
    return ticks.QuadPart / 10;
}

static int failed(const char *operation) {
    fprintf(stderr, "measure_windows: %s failed (Win32 %lu)\n", operation, GetLastError());
    return 127;
}

int wmain(int argc, wchar_t **argv) {
    if (argc != 5 || wcscmp(argv[1], L"--rusage") != 0) {
        fprintf(stderr, "usage: measure_windows --rusage stats-file timeout-ms command-line\n");
        return 127;
    }
    DWORD timeout = wcstoul(argv[3], NULL, 10);
    HANDLE job = CreateJobObjectW(NULL, NULL);
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = {0};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!job || !SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits, sizeof limits))
        return failed("create kill-on-close job");

    STARTUPINFOW start = {0};
    start.cb = sizeof start;
    start.dwFlags = STARTF_USESTDHANDLES;
    start.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    start.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    start.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    PROCESS_INFORMATION child = {0};
    LARGE_INTEGER frequency, before, after;
    if (!QueryPerformanceFrequency(&frequency) || !QueryPerformanceCounter(&before))
        return failed("start clock");
    if (!CreateProcessW(NULL, argv[4], NULL, NULL, TRUE, CREATE_SUSPENDED, NULL, NULL, &start, &child))
        return failed("CreateProcessW");

    // Assign before user code can spawn descendants. The non-inheritable
    // job is also closed by the OS if the parent harness kills this launcher.
    if (!AssignProcessToJobObject(job, child.hProcess)) {
        failed("AssignProcessToJobObject");
        TerminateProcess(child.hProcess, 127);
        WaitForSingleObject(child.hProcess, INFINITE);
        return 127;
    }
    if (ResumeThread(child.hThread) == (DWORD)-1)
        return failed("ResumeThread");
    CloseHandle(child.hThread);
    DWORD result = WaitForSingleObject(child.hProcess, timeout);
    if (result == WAIT_TIMEOUT) {
        CloseHandle(job);
        WaitForSingleObject(child.hProcess, INFINITE);
        fprintf(stderr, "measure_windows: timeout after %lu ms\n", timeout);
        return 124;
    }
    if (result != WAIT_OBJECT_0 || !QueryPerformanceCounter(&after))
        return failed("wait for child");

    DWORD status;
    FILETIME creation, exit_time, kernel, user;
    PROCESS_MEMORY_COUNTERS memory = {0};
    if (!GetExitCodeProcess(child.hProcess, &status) ||
        !GetProcessTimes(child.hProcess, &creation, &exit_time, &kernel, &user) ||
        !GetProcessMemoryInfo(child.hProcess, &memory, sizeof memory))
        return failed("read child counters");
    CloseHandle(child.hProcess);
    CloseHandle(job);
    if (!memory.PeakWorkingSetSize) {
        fprintf(stderr, "measure_windows: child peak working set unavailable\n");
        return 127;
    }
    long long ns = (long long)((after.QuadPart - before.QuadPart) * 1e9 / frequency.QuadPart);
    FILE *stats = _wfopen(argv[2], L"w");
    if (!stats || fprintf(stats, "%lu %lld %zu %llu %llu\n", status, ns,
                          memory.PeakWorkingSetSize / 1024, micros(user), micros(kernel)) < 0 ||
        fclose(stats) != 0) {
        fprintf(stderr, "measure_windows: cannot write child counters\n");
        return 127;
    }
    return (int)status;
}
