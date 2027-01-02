#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <aclapi.h>
#include <userenv.h>
#include <cstdio>
#include <string>
#include <vector>

struct Failure {
    const char *operation;
    DWORD error;
};

struct Reply {
    DWORD pid, error;
    char failure[64];
};

static bool respond(const char *failure = "", DWORD error = 0) {
    Reply reply{GetCurrentProcessId(), error, {}};
    std::snprintf(reply.failure, sizeof(reply.failure), "%s", failure);
    DWORD size = 0;
    return WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), &reply, sizeof(reply), &size, nullptr)
           && size == sizeof(reply);
}

static void check(bool ok, const char *operation) {
    if (!ok) throw Failure{operation, GetLastError()};
}

// Match the runtime's explicit Unicode environment without inheriting CI variables.
static std::vector<wchar_t> environment() {
    wchar_t system[MAX_PATH], windows[MAX_PATH], scratch[MAX_PATH];
    UINT length = GetSystemDirectoryW(system, MAX_PATH);
    check(length && length < MAX_PATH, "GetSystemDirectory");
    length = GetSystemWindowsDirectoryW(windows, MAX_PATH);
    check(length && length < MAX_PATH, "GetSystemWindowsDirectory");
    length = GetFullPathNameW(L"out", MAX_PATH, scratch, nullptr);
    check(length && length < MAX_PATH, "GetFullPathName(out)");

    std::vector<wchar_t> block;
    auto add = [&](const wchar_t *key, const std::wstring &value) {
        std::wstring entry = std::wstring(key) + L"=" + value;
        block.insert(block.end(), entry.begin(), entry.end());
        block.push_back(L'\0');
    };
    add(L"APPDATA", scratch);
    add(L"COMSPEC", std::wstring(system) + L"\\cmd.exe");
    add(L"HOME", scratch);
    add(L"LOCALAPPDATA", scratch);
    add(L"PATH", system);
    add(L"SYSTEMROOT", windows);
    add(L"TEMP", scratch);
    add(L"TMP", scratch);
    add(L"TMPDIR", scratch);
    add(L"USERPROFILE", scratch);
    add(L"WINDIR", windows);
    block.push_back(L'\0');
    return block;
}

static void grant(PSID sid, const wchar_t *path, DWORD rights, DWORD inheritance = NO_INHERITANCE) {
    wchar_t full[MAX_PATH];
    DWORD length = GetFullPathNameW(path, MAX_PATH, full, nullptr);
    check(length && length < MAX_PATH, "GetFullPathName");
    PACL current = nullptr, updated = nullptr;
    PSECURITY_DESCRIPTOR descriptor = nullptr;
    DWORD error = GetNamedSecurityInfoW(full, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
                                        nullptr, nullptr, &current, nullptr, &descriptor);
    if (error) throw Failure{"GetNamedSecurityInfo", error};
    EXPLICIT_ACCESS_W entry{};
    entry.grfAccessPermissions = rights;
    entry.grfAccessMode = GRANT_ACCESS;
    entry.grfInheritance = inheritance;
    BuildTrusteeWithSidW(&entry.Trustee, sid);
    error = SetEntriesInAclW(1, &entry, current, &updated);
    if (!error) {
        error = SetNamedSecurityInfoW(full, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
                                      nullptr, nullptr, updated, nullptr);
    }
    LocalFree(updated);
    LocalFree(descriptor);
    if (error) throw Failure{"grant fixture ACL", error};
}

static PROCESS_INFORMATION launch(STARTUPINFOW *startup, DWORD flags, wchar_t *command, void *env) {
    wchar_t exe[MAX_PATH];
    DWORD length = GetModuleFileNameW(nullptr, exe, MAX_PATH);
    check(length && length < MAX_PATH, "GetModuleFileName");
    PROCESS_INFORMATION process{};
    check(CreateProcessW(exe, command, nullptr, nullptr, TRUE, flags | CREATE_NO_WINDOW,
                         env, nullptr, startup, &process), "CreateProcess");
    CloseHandle(process.hThread);
    return process;
}

static void confined(bool child) {
    DWORD isolated = 0, size = 0;
    check(GetTokenInformation(GetCurrentProcessToken(), TokenIsAppContainer,
                              &isolated, sizeof(isolated), &size) && isolated, "AppContainer token");
    check(GetEnvironmentVariableW(L"SYSTEMROOT", nullptr, 0) &&
          GetEnvironmentVariableW(L"LOCALAPPDATA", nullptr, 0) &&
          GetEnvironmentVariableW(L"TEMP", nullptr, 0), "AppContainer environment");
    check(!GetEnvironmentVariableW(L"CADRE_PROBE_PARENT_ONLY", nullptr, 0) &&
          GetLastError() == ERROR_ENVVAR_NOT_FOUND, "parent environment leaked");
    char byte = 0;
    HANDLE input = CreateFileW(L"input", GENERIC_READ, FILE_SHARE_READ, nullptr,
                               OPEN_EXISTING, 0, nullptr);
    check(input != INVALID_HANDLE_VALUE && ReadFile(input, &byte, 1, &size, nullptr)
          && size == 1 && byte == 'x', "read input");
    CloseHandle(input);
    HANDLE denied = CreateFileW(L"input", GENERIC_WRITE, FILE_SHARE_READ, nullptr,
                                OPEN_EXISTING, 0, nullptr);
    check(denied == INVALID_HANDLE_VALUE && GetLastError() == ERROR_ACCESS_DENIED,
          "expected write denial");
    HANDLE output = CreateFileW(child ? L"out\\child" : L"out\\descendant", GENERIC_WRITE,
                                0, nullptr, CREATE_NEW, 0, nullptr);
    check(output != INVALID_HANDLE_VALUE && WriteFile(output, "ok", 2, &size, nullptr)
          && size == 2, "write output");
    CloseHandle(output);

    HANDLE request = GetStdHandle(STD_INPUT_HANDLE), reply = GetStdHandle(STD_OUTPUT_HANDLE);
    check(ReadFile(request, &byte, 1, &size, nullptr) && size == 1 && byte == 'Q', "oracle challenge");
    check(respond(), "oracle reply");
    if (child) {
        STARTUPINFOW startup{};
        startup.cb = sizeof(startup);
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = request;
        startup.hStdOutput = startup.hStdError = reply;
        wchar_t command[] = L"probe.exe descendant";
        CloseHandle(launch(&startup, 0, command, nullptr).hProcess);
    }
    Sleep(30000);
}

static void run(PSID sid, HANDLE &job) {
    grant(sid, L".", FILE_GENERIC_READ | FILE_GENERIC_EXECUTE);
    grant(sid, L"probe.exe", FILE_GENERIC_READ | FILE_GENERIC_EXECUTE);
    grant(sid, L"input", FILE_GENERIC_READ);
    grant(sid, L"out", FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE,
          SUB_CONTAINERS_AND_OBJECTS_INHERIT);
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits{};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits, sizeof(limits)),
          "SetInformationJobObject");
    SECURITY_ATTRIBUTES inherit{sizeof(inherit), nullptr, TRUE};
    HANDLE request = nullptr, reply = nullptr, pipes[2]{};
    check(CreatePipe(&pipes[0], &request, &inherit, 0) && CreatePipe(&reply, &pipes[1], &inherit, 0),
          "CreatePipe");
    SECURITY_CAPABILITIES caps{};
    caps.AppContainerSid = sid;
    SIZE_T bytes = 0;
    InitializeProcThreadAttributeList(nullptr, 3, 0, &bytes);
    std::vector<BYTE> storage(bytes);
    auto attrs = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(storage.data());
    check(InitializeProcThreadAttributeList(attrs, 3, 0, &bytes), "InitializeProcThreadAttributeList");
    // Assign the job at process creation, before the child can spawn any descendants.
    check(UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_JOB_LIST,
                                    &job, sizeof(job), nullptr, nullptr), "JOB_LIST");
    check(UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                                    &caps, sizeof(caps), nullptr, nullptr), "SECURITY_CAPABILITIES");
    check(UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                    pipes, sizeof(pipes), nullptr, nullptr), "HANDLE_LIST");
    STARTUPINFOEXW startup{};
    startup.StartupInfo.cb = sizeof(startup);
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = pipes[0];
    startup.StartupInfo.hStdOutput = startup.StartupInfo.hStdError = pipes[1];
    startup.lpAttributeList = attrs;
    wchar_t command[] = L"probe.exe child";
    check(SetEnvironmentVariableW(L"CADRE_PROBE_PARENT_ONLY", L"1"), "set parent marker");
    auto env = environment();
    auto child = launch(&startup.StartupInfo, EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                        command, env.data());
    DeleteProcThreadAttributeList(attrs);
    CloseHandle(pipes[0]);
    CloseHandle(pipes[1]);
    DWORD size = 0, pids[2]{};
    check(WriteFile(request, "QQ", 2, &size, nullptr) && size == 2, "oracle request");
    ULONGLONG deadline = GetTickCount64() + 10000;
    for (DWORD &pid : pids) {
        Reply message{};
        while (true) {
            check(PeekNamedPipe(reply, nullptr, 0, nullptr, &size, nullptr), "PeekNamedPipe");
            if (size >= sizeof(message)) break;
            if (GetTickCount64() >= deadline) throw Failure{"oracle timeout", WAIT_TIMEOUT};
            Sleep(20);
        }
        check(ReadFile(reply, &message, sizeof(message), &size, nullptr)
              && size == sizeof(message), "oracle response");
        if (message.failure[0]) {
            std::fprintf(stderr, "PID %lu: %.64s\n", message.pid, message.failure);
            throw Failure{"confined operation", message.error};
        }
        pid = message.pid;
    }
    CloseHandle(request);
    CloseHandle(reply);
    check(pids[0] == child.dwProcessId && pids[0] != pids[1], "distinct child and descendant");
    HANDLE processes[] = {child.hProcess,
                          OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pids[1])};
    for (HANDLE process : processes) {
        BOOL member = FALSE;
        check(process && IsProcessInJob(process, job, &member) && member &&
              WaitForSingleObject(process, 0) == WAIT_TIMEOUT, "live job member");
    }
    std::printf("AppContainer: %lu and %lu denied input writes and answered over pipes\n", pids[0], pids[1]);
    check(CloseHandle(job), "close job");
    job = nullptr;
    check(WaitForMultipleObjects(2, processes, TRUE, 5000) == WAIT_OBJECT_0, "job teardown");
    for (HANDLE process : processes) CloseHandle(process);
}

int wmain(int argc, wchar_t **argv) {
    if (argc != 2) return 1;
    std::wstring name = L"Cadre.M0." + std::to_wstring(GetCurrentProcessId()) +
                        L"." + std::to_wstring(GetTickCount64());
    PSID sid = nullptr;
    HANDLE job = nullptr;
    int result = 0;
    try {
        if (wcscmp(argv[1], L"fixture") != 0) {
            confined(wcscmp(argv[1], L"child") == 0);
            return 1; // The job should terminate both processes before their watchdog expires.
        }
        TOKEN_ELEVATION elevation{};
        DWORD size = 0;
        check(GetTokenInformation(GetCurrentProcessToken(), TokenElevation,
                                  &elevation, sizeof(elevation), &size), "TokenElevation");
        std::printf("Launcher elevated: %lu\n", elevation.TokenIsElevated);
        HRESULT hr = CreateAppContainerProfile(name.c_str(), name.c_str(), name.c_str(), nullptr, 0, &sid);
        if (FAILED(hr)) throw Failure{"CreateAppContainerProfile", static_cast<DWORD>(hr)};
        job = CreateJobObjectW(nullptr, nullptr);
        check(job != nullptr, "CreateJobObject");
        run(sid, job);
    } catch (Failure failure) {
        if (wcscmp(argv[1], L"fixture") != 0) {
            respond(failure.operation, failure.error);
            return 1;
        }
        if (job) CloseHandle(job);
        std::fprintf(stderr, "%s failed (0x%08lx)\n", failure.operation, failure.error);
        result = 1;
    }
    if (sid) {
        FreeSid(sid);
        HRESULT hr = DeleteAppContainerProfile(name.c_str());
        if (FAILED(hr)) {
            std::fprintf(stderr, "DeleteAppContainerProfile failed (0x%08lx)\n", hr);
            return 1;
        }
    }
    return result;
}
