// Native consumer of the public ABI, independent of Trout object emission.
#include "../include/trout_rt.h"
#include <windows.h>
#include <psapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "failed %s at %d\n", #expr, __LINE__); exit(2); } } while (0)

static SIZE_T page, granularity;

static MEMORY_BASIC_INFORMATION query(void *address) {
    MEMORY_BASIC_INFORMATION info;
    CHECK(VirtualQuery(address, &info, sizeof info) == sizeof info);
    return info;
}

static void mapping(SIZE_T size, int fault) {
    void *owner = NULL;
    unsigned char *data = trout_rt_vm_map(&owner, size);
    CHECK(data && owner);
    MEMORY_BASIC_INFORMATION region = query(data);
    unsigned char *base = region.AllocationBase;
    SIZE_T header = 3 * sizeof(void *);
    CHECK((uintptr_t)base % granularity == 0);
    CHECK(region.BaseAddress == base + page && region.BaseAddress == owner);
    CHECK(data == base + page + header);
    CHECK(region.State == MEM_COMMIT && region.Protect == PAGE_READWRITE);
    CHECK(region.RegionSize == (size + header + page - 1) / page * page);
    unsigned char *end = base + page + region.RegionSize;
    CHECK(query(base).State == MEM_RESERVE && query(base).RegionSize == page);
    CHECK(query(end).State == MEM_RESERVE && query(end).RegionSize == page);
    CHECK(query(end).AllocationBase == base);
    if (fault) {
        *(volatile unsigned char *)(fault < 0 ? base + page - 1 : end) = 1;
        exit(3);
    }
    for (SIZE_T i = 0; i < size; ++i) CHECK(data[i] == 0);
    memset(data, 0xab, size);
    CHECK(!trout_rt_vm_map(&owner, -1));
    CHECK(!trout_rt_vm_map(&owner, INT64_MAX));
    CHECK(!trout_rt_vm_map(&owner, INT64_MAX / 2));
    CHECK(owner == region.BaseAddress);
    trout_rt_vm_drop(&owner);
    CHECK(!owner && query(base).State == MEM_FREE && query(end).State == MEM_FREE);
    trout_rt_vm_drop(&owner);
}

static void console(void) {
    // Use a private screen buffer even on a non-interactive Actions worker.
    FreeConsole();
    CHECK(AllocConsole());
    HANDLE screen = CreateConsoleScreenBuffer(GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, CONSOLE_TEXTMODE_BUFFER, NULL);
    CHECK(screen != INVALID_HANDLE_VALUE && SetStdHandle(STD_OUTPUT_HANDLE, screen));
    trout_rt_print_str("AΩ");
    WCHAR result[2];
    DWORD read = 0;
    COORD origin = {0, 0};
    CHECK(ReadConsoleOutputCharacterW(screen, result, 2, origin, &read));
    CHECK(read == 2 && result[0] == L'A' && result[1] == 0x3a9);
    CHECK(CloseHandle(screen));
    CHECK(FreeConsole());
}

static LONGLONG ticks(void) {
    LARGE_INTEGER t;
    CHECK(QueryPerformanceCounter(&t));
    return t.QuadPart;
}

static void measure(void) {
    LARGE_INTEGER freq;
    CHECK(QueryPerformanceFrequency(&freq));
    const double us = 1e6 / freq.QuadPart;
    const SIZE_T bytes = 1024 * 1024;
    for (int i = 0; i < 32; ++i) {
        void *owner = NULL;
        LONGLONG start = ticks();
        unsigned char *data = trout_rt_vm_map(&owner, bytes);
        LONGLONG reserved = ticks();
        CHECK(data);
        for (SIZE_T n = 0; n < bytes; n += page) ((volatile unsigned char *)data)[n] = 1;
        LONGLONG touched = ticks();
        MEMORY_BASIC_INFORMATION info = query(data);
        PROCESS_MEMORY_COUNTERS_EX counters;
        CHECK(GetProcessMemoryInfo(GetCurrentProcess(), (PROCESS_MEMORY_COUNTERS *)&counters, sizeof counters));
        LONGLONG before = ticks();
        trout_rt_vm_drop(&owner);
        LONGLONG released = ticks();
        CHECK(!owner && query(info.AllocationBase).State == MEM_FREE);
        LONGLONG churn = ticks();
        for (int j = 0; j < 100; ++j) {
            CHECK(trout_rt_vm_map(&owner, page) && trout_rt_vm_map(&owner, page));
            trout_rt_vm_drop(&owner);
        }
        LONGLONG done = ticks();
        printf("%.3f %.3f %.3f %.3f %zu %zu %zu %zu\n",
            (reserved-start)*us, (touched-reserved)*us, (released-before)*us,
            (done-churn)*us, info.RegionSize + 2*page, info.RegionSize,
            counters.PrivateUsage, counters.PeakPagefileUsage);
    }
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    SetErrorMode(SEM_NOGPFAULTERRORBOX);
    SYSTEM_INFO system;
    GetSystemInfo(&system);
    page = system.dwPageSize;
    granularity = system.dwAllocationGranularity;
    const char *mode = argv[1];
    if (!strcmp(mode, "map")) {
        CHECK(!trout_rt_vm_map(NULL, 1));
        mapping(0, 0);
        mapping(page - 3 * sizeof(void *), 0);
        mapping(page, 0);
        mapping(3 * page + 1, 0);
        void *owner = NULL;
        int64_t *table = trout_rt_vm_map(&owner, 8 * sizeof(int64_t));
        CHECK(table && trout_rt_pool_op(table, 8, 0, 1, 1) > 0);
        CHECK(trout_rt_pool_op(table, 8, 2, 0, 0) == 0);
        CHECK(trout_rt_pool_op(table, 8, 2, 0, 0) == -1);
        trout_rt_vm_drop(&owner);
    } else if (!strcmp(mode, "low")) mapping(page, -1);
    else if (!strcmp(mode, "high")) mapping(page, 1);
    else if (!strcmp(mode, "console")) console();
    else if (!strcmp(mode, "measure")) measure();
    else if (!strcmp(mode, "text")) {
        const uint8_t binary[] = {0, 255, 13, 10, 0};
        trout_rt_print_str("Trout 水 🐟");
        trout_rt_print_bytes(binary, sizeof binary);
        trout_rt_print_i64(INT64_MIN);
        return 37;
    } else if (!strcmp(mode, "pipe")) {
        static uint8_t block[1024 * 1024];
        memset(block, 'x', sizeof block);
        LARGE_INTEGER freq;
        CHECK(QueryPerformanceFrequency(&freq));
        for (int i = 0; i < 32; ++i) {
            LONGLONG t = ticks();
            trout_rt_print_bytes(block, sizeof block);
            fprintf(stderr, "%.6f\n", (double)(ticks() - t) / freq.QuadPart);
        }
    } else trout_rt_trap(atoi(mode));
    return 0;
}
