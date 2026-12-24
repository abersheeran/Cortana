// Only the stable Node-API C entry points below are needed. Resolve them from
// the host executable so the same binary runs in Node and Electron.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdint.h>

typedef void *(*Callback)(void *, void *);
typedef void (*Finalizer)(void *, void *, void *);
static int (*create_function)(void *, const char *, size_t, Callback, void *, void **);
static int (*set_named_property)(void *, void *, const char *, void *);
static int (*get_cb_info)(void *, void *, size_t *, void **, void **, void **);
static int (*get_value_uint32)(void *, void *, uint32_t *);
static int (*create_external)(void *, void *, Finalizer, void *, void **);
static int (*get_value_external)(void *, void *, void **);
static int (*throw_error)(void *, const char *, const char *);

typedef struct { HANDLE handle; } Job;

static void *fail(void *env, const char *message) {
    throw_error(env, NULL, message);
    return NULL;
}

static void release(Job *job) {
    if (job->handle) {
        CloseHandle(job->handle);
        job->handle = NULL;
    }
}

static void finalize(void *env, void *data, void *hint) {
    release(data);
    HeapFree(GetProcessHeap(), 0, data);
}

static void *createJob(void *env, void *info) {
    Job *job = HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, sizeof(Job));
    if (!job) return fail(env, "Cannot allocate a Windows job");
    job->handle = CreateJobObjectW(NULL, NULL);
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = {0};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    void *value;
    if (!job->handle ||
        !SetInformationJobObject(job->handle, JobObjectExtendedLimitInformation, &limits, sizeof(limits)) ||
        create_external(env, job, finalize, NULL, &value)) {
        finalize(env, job, NULL);
        return fail(env, "Cannot create a kill-on-close Windows job");
    }
    return value;
}

static Job *arguments(void *env, void *info, uint32_t *pid) {
    void *args[2], *data;
    size_t count = pid ? 2 : 1;
    if (get_cb_info(env, info, &count, args, NULL, NULL) || count < (pid ? 2u : 1u) ||
        get_value_external(env, args[0], &data) || !data ||
        (pid && (get_value_uint32(env, args[1], pid) || !*pid))) {
        fail(env, "Invalid Windows job arguments");
        return NULL;
    }
    return data;
}

static void *assignPid(void *env, void *info) {
    uint32_t pid;
    Job *job = arguments(env, info, &pid);
    if (!job) return NULL;
    if (!job->handle) return fail(env, "Windows job already closed");
    DWORD access = PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE;
    HANDLE child = OpenProcess(access, FALSE, pid);
    if (!child) return fail(env, "Cannot open the backend process");
    if (!AssignProcessToJobObject(job->handle, child)) {
        // As in libuv's signal-zero check, the exit code can be available before
        // the handle is signaled. The handle also covers a real exit code of 259.
        DWORD code;
        BOOL exited = (GetExitCodeProcess(child, &code) && code != STILL_ACTIVE) ||
                      WaitForSingleObject(child, 0) == WAIT_OBJECT_0;
        CloseHandle(child);
        if (exited) return NULL;
        return fail(env, "Cannot assign the backend to its Windows job");
    }
    CloseHandle(child);
    return NULL;
}

static void *terminateJob(void *env, void *info) {
    Job *job = arguments(env, info, NULL);
    if (job && job->handle) {
        TerminateJobObject(job->handle, 1);
        release(job); // KILL_ON_JOB_CLOSE also covers a failed explicit termination.
    }
    return NULL;
}

static void *closeJob(void *env, void *info) {
    Job *job = arguments(env, info, NULL);
    if (job) release(job);
    return NULL;
}

__declspec(dllexport) void *napi_register_module_v1(void *env, void *exports) {
    HMODULE host = GetModuleHandleW(NULL);
    void *fn;
#define LOAD(name) do { \
    *(FARPROC *)&name = GetProcAddress(host, "napi_" #name); \
    if (!name) return throw_error ? fail(env, "Missing Node-API symbol napi_" #name) : NULL; \
} while (0)
    LOAD(throw_error);
    LOAD(create_function);
    LOAD(set_named_property);
    LOAD(get_cb_info);
    LOAD(get_value_uint32);
    LOAD(create_external);
    LOAD(get_value_external);
#define EXPORT(name) do { \
    if (create_function(env, #name, sizeof(#name) - 1, name, NULL, &fn) || \
        set_named_property(env, exports, #name, fn)) return fail(env, "Cannot export " #name); \
} while (0)
    EXPORT(createJob);
    EXPORT(assignPid);
    EXPORT(terminateJob);
    EXPORT(closeJob);
    return exports;
}
