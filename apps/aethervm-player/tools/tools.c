// AetherVM Tools for Windows, which runs inside a virtual machine. It installs itself, and then
// shares copied text with the computer that the machine runs on, and receives files from it.
//
// It is meant for Windows 95 and everything newer. So it is a 32-bit program without a C library,
// and it looks up the functions that Windows 95 lacks when it runs. The other end of the channel is
// `crates/aethervm-core/src/devices/tools.rs`.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <shellapi.h>

#define NAME "AetherVM Tools"
#define VERSION "1.1"
#define VERSION_NUMBER 2 // For AetherVM
#define CLASS_NAME "AetherVMTools"
#define FILE_NAME "AetherVMTools.exe"
#define CURRENT "Software\\Microsoft\\Windows\\CurrentVersion"
#define RUN_KEY CURRENT "\\Run"
#define REMOVE_KEY CURRENT "\\Uninstall\\AetherVMTools"

// ---- The channel to AetherVM ----

#define MAGIC 0x4D566541 // "AeVM"
#define PORT 0x5658
#define HELLO 1
#define TEXT_NUMBER 2
#define TAKE_TEXT 3
#define GIVE_TEXT 4
#define NEXT_FILE 5
#define READ_FILE 6
#define FILE_DONE 7
#define NO_MEMORY 0xFFFFFFFF
#define NO_HOST 0xFFFFFFFE
#define WAIT 0xFFFFFFFC
#define FIRST_ERROR 0xFFFFFFF0
#define PIECE_SIZE (256 << 10)
#define LONGEST_TEXT (1 << 20)
#define PAGE_SIZE 0x1000

typedef struct {
    DWORD command, address, size;
} Request;

// The compiler may call these.
#pragma function(memset, memcpy)
void *__cdecl memset(void *to, int val, size_t size) {
    BYTE *at = to;
    while (size--) *at++ = (BYTE)val;
    return to;
}
void *__cdecl memcpy(void *to, const void *from, size_t size) {
    BYTE *at = to;
    const BYTE *source = from;
    while (size--) *at++ = *source++;
    return to;
}

// Windows lets no program read ports, except the old ones. AetherVM answers before Windows
// notices. Without AetherVM, this skips the instruction.
static LONG WINAPI on_fault(EXCEPTION_POINTERS *fault) {
    CONTEXT *context = fault->ContextRecord;
    if (fault->ExceptionRecord->ExceptionCode == EXCEPTION_PRIV_INSTRUCTION
        && *(BYTE *)context->Eip == 0xED && context->Edx == PORT) {
        context->Eip++;
        context->Eax = NO_HOST;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

static DWORD read_port(const Request *request) {
    DWORD answer;
    __asm {
        mov eax, MAGIC
        mov ecx, request
        mov edx, PORT
        in eax, dx
        mov answer, eax
    }
    return answer;
}

static DWORD ask(DWORD command, void *data, DWORD size) {
    Request request;
    DWORD answer = NO_MEMORY;
    int i;
    request.command = command;
    request.address = (DWORD)data;
    request.size = size;
    for (i = 0; i < 20 && answer == NO_MEMORY; i++) {
        // AetherVM cannot reach memory that Windows has not brought in yet.
        volatile BYTE *memory = data;
        DWORD at;
        for (at = 0; memory && at < size; at += PAGE_SIZE) memory[at] = memory[at];
        if (memory && size) memory[size - 1] = memory[size - 1];
        answer = read_port(&request);
    }
    return answer;
}

// ---- Copied text ----

typedef DWORD(WINAPI *GetNumber)(void);
typedef BOOL(WINAPI *ToSession)(DWORD, DWORD *);

static GetNumber sequence_number, console_session;
static ToSession process_session;
static UINT private_format;
static BOOL is_old; // Windows 95, 98 or Me
static HWND next_viewer;
static DWORD changes; // Counts for Windows 95, which does not
static DWORD known;   // The number of what both sides have
static DWORD taken;   // The number of the last text from the host

static DWORD clipboard_number(void) {
    return sequence_number ? sequence_number() : changes;
}

// Several users can be signed in, but only one sits in front of the screen.
static BOOL is_in_front(void) {
    DWORD session;
    if (!console_session || !process_session) return TRUE;
    return process_session(GetCurrentProcessId(), &session) && session == console_session();
}

// Returns whether the clipboard could be read.
static BOOL give_text(HWND window) {
    HANDLE memory;
    if (!OpenClipboard(window)) return FALSE;
    // Programs that keep passwords mark them so.
    memory = IsClipboardFormatAvailable(private_format) ? NULL
        : GetClipboardData(is_old ? CF_TEXT : CF_UNICODETEXT);
    if (memory) {
        const void *text = GlobalLock(memory);
        WCHAR *copy = VirtualAlloc(NULL, LONGEST_TEXT, MEM_COMMIT, PAGE_READWRITE);
        if (text && copy) {
            DWORD count = 0, size = GlobalSize(memory);
            const DWORD most = LONGEST_TEXT / 2;
            if (is_old) {
                const char *letters = text;
                while (count < size && letters[count]) count++;
                count = MultiByteToWideChar(CP_ACP, 0, letters, count, copy, most);
            } else {
                const WCHAR *letters = text;
                size /= 2;
                while (count < size && count < most && letters[count]) count++;
                if (count < most) memcpy(copy, letters, count * 2);
                else count = 0; // Too long
            }
            if (count) ask(GIVE_TEXT, copy, count * 2);
        }
        if (copy) VirtualFree(copy, 0, MEM_RELEASE);
        if (text) GlobalUnlock(memory);
    }
    CloseClipboard();
    return TRUE;
}

// Puts text into memory that the clipboard can have.
static HANDLE to_clipboard_memory(const WCHAR *text, int count) {
    int size = is_old ? WideCharToMultiByte(CP_ACP, 0, text, count, NULL, 0, NULL, NULL) + 1
                      : (count + 1) * 2;
    HANDLE memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_DDESHARE | GMEM_ZEROINIT, size);
    void *copy = memory ? GlobalLock(memory) : NULL;
    if (!copy) return NULL;
    if (is_old) WideCharToMultiByte(CP_ACP, 0, text, count, copy, size - 1, NULL, NULL);
    else memcpy(copy, text, count * 2);
    GlobalUnlock(memory);
    return memory;
}

static BOOL take_text(HWND window) {
    BOOL done = FALSE;
    WCHAR *text = VirtualAlloc(NULL, LONGEST_TEXT, MEM_COMMIT, PAGE_READWRITE);
    DWORD size;
    if (!text) return FALSE;
    size = ask(TAKE_TEXT, text, LONGEST_TEXT);
    if (size <= LONGEST_TEXT && OpenClipboard(window)) {
        HANDLE memory = to_clipboard_memory(text, size / 2);
        if (memory) {
            EmptyClipboard();
            if (!SetClipboardData(is_old ? CF_TEXT : CF_UNICODETEXT, memory)) GlobalFree(memory);
        }
        CloseClipboard();
        done = TRUE;
    }
    VirtualFree(text, 0, MEM_RELEASE);
    return done;
}

static void look(HWND window) {
    DWORD number = clipboard_number(), offered;
    if (!is_in_front()) return;
    if (number != known && give_text(window)) known = number;
    offered = ask(TEXT_NUMBER, NULL, 0);
    if (offered && offered < FIRST_ERROR && offered != taken && take_text(window)) {
        taken = offered;
        known = clipboard_number();
    }
}

// ---- Files ----

typedef struct {
    DWORD is_file, size[2];
    FILETIME time;
    WCHAR name[1];
} Entry;

// Long enough for every name that Windows allows
#define LONGEST_PATH 0x10000
static WCHAR path[LONGEST_PATH + MAX_PATH];
static WCHAR top[MAX_PATH]; // The name that the folder being copied got on the desktop

static int length(const WCHAR *text) {
    int count = 0;
    while (text[count]) count++;
    return count;
}

// Windows 95 has no functions for UTF-16. What its alphabet lacks becomes "_".
static const char *for_old(const WCHAR *name) {
    static char old[MAX_PATH];
    if (!WideCharToMultiByte(CP_ACP, 0, name, -1, old, MAX_PATH, "_", NULL)) old[0] = 0;
    return old;
}

static BOOL exists(const WCHAR *name) {
    return (is_old ? GetFileAttributesA(for_old(name)) : GetFileAttributesW(name)) != 0xFFFFFFFF;
}

static BOOL make_folder(const WCHAR *name) {
    return is_old ? CreateDirectoryA(for_old(name), NULL) : CreateDirectoryW(name, NULL);
}

static HANDLE make_file(const WCHAR *name) {
    return is_old ? CreateFileA(for_old(name), GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL)
                  : CreateFileW(name, GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL);
}

// Puts the desktop's folder into `path` and returns its length.
static int find_desktop(void) {
    static const char folders[] = CURRENT "\\Explorer\\Shell Folders";
    DWORD size = (MAX_PATH - 1) * sizeof(WCHAR), kind = REG_NONE;
    HKEY key;
    LONG result = RegOpenKeyExA(HKEY_CURRENT_USER, folders, 0, KEY_QUERY_VALUE, &key);
    memset(path, 0, MAX_PATH * sizeof(WCHAR));
    if (result) return 0;
    if (is_old) {
        char old[MAX_PATH] = {0};
        size = MAX_PATH - 1;
        result = RegQueryValueExA(key, "Desktop", NULL, &kind, (BYTE *)old, &size);
        MultiByteToWideChar(CP_ACP, 0, old, -1, path, MAX_PATH);
    } else {
        result = RegQueryValueExW(key, L"Desktop", NULL, &kind, (BYTE *)path, &size);
    }
    RegCloseKey(key);
    return result || kind != REG_SZ ? 0 : length(path);
}

// Finds a name on the desktop that is still free, such as "name (2).txt".
static void choose_top(const WCHAR *name, BOOL is_file, int desktop) {
    int count = length(name), dot = count, number, i;
    if (count > MAX_PATH - 16) count = dot = MAX_PATH - 16;
    for (i = count - 1; is_file && i > 0; i--) {
        if (name[i] == '.') {
            dot = i;
            break;
        }
    }
    for (number = 1; number < 10000; number++) {
        char mark[16] = "";
        int at = dot;
        if (number > 1) wsprintfA(mark, " (%d)", number);
        memcpy(top, name, dot * sizeof(WCHAR));
        for (i = 0; mark[i]; i++) top[at++] = mark[i];
        memcpy(top + at, name + dot, (count - dot) * sizeof(WCHAR));
        top[at + count - dot] = 0;
        memcpy(path + desktop, top, (length(top) + 1) * sizeof(WCHAR));
        if (!exists(path)) return;
    }
}

// Decides where this folder or file goes, and puts that into `path`.
static BOOL choose_path(const Entry *entry) {
    const WCHAR *name = entry->name;
    int desktop = find_desktop(), first = 0, start, count = length(name);
    if (!desktop || count >= LONGEST_PATH - MAX_PATH) return FALSE;
    path[desktop++] = '\\';
    while (name[first] && name[first] != '\\') first++;
    if (!name[first]) {
        choose_top(name, entry->is_file, desktop);
        return TRUE;
    }
    // This is in a folder that came before, perhaps under another name.
    start = desktop + length(top);
    memcpy(path + desktop, top, length(top) * sizeof(WCHAR));
    memcpy(path + start, name + first, (count - first + 1) * sizeof(WCHAR));
    return TRUE;
}

static DWORD last_error(void) {
    DWORD error = GetLastError();
    return error ? error : ERROR_GEN_FAILURE;
}

// Fetches the data of a file. Returns Windows' error number, or 0.
static DWORD receive_file(FILETIME time, void *buffer) {
    DWORD size, written, error = 0;
    HANDLE file = make_file(path);
    if (file == INVALID_HANDLE_VALUE) return last_error();
    while (!error && (size = ask(READ_FILE, buffer, PIECE_SIZE)) != 0) {
        if (size == WAIT) Sleep(1);
        else if (size >= FIRST_ERROR) error = ERROR_OPERATION_ABORTED;
        else if (!WriteFile(file, buffer, size, &written, NULL)) error = last_error();
        else if (written != size) error = ERROR_DISK_FULL;
    }
    if (!error) SetFileTime(file, NULL, NULL, &time);
    if (!CloseHandle(file) && !error) error = last_error();
    if (error) {
        if (is_old) DeleteFileA(for_old(path));
        else DeleteFileW(path);
    }
    return error;
}

static DWORD WINAPI receive_files(void *unused) {
    Entry *entry = VirtualAlloc(NULL, PIECE_SIZE, MEM_COMMIT, PAGE_READWRITE);
    BOOL is_busy = FALSE;
    (void)unused;
    while (entry) {
        DWORD size, error = 0;
        if (!is_busy && !is_in_front()) {
            Sleep(1000);
            continue;
        }
        size = ask(NEXT_FILE, entry, PIECE_SIZE);
        is_busy = size == WAIT || (size && size < FIRST_ERROR);
        if (!size || size >= FIRST_ERROR) {
            Sleep(is_busy ? 1 : 250);
            continue;
        }
        if (!choose_path(entry)) error = ERROR_PATH_NOT_FOUND;
        else if (entry->is_file) error = receive_file(entry->time, entry);
        else if (!make_folder(path)) error = last_error();
        ask(FILE_DONE, NULL, error);
    }
    return 1;
}

static LRESULT CALLBACK on_message(HWND window, UINT message, WPARAM w, LPARAM l) {
    switch (message) {
    case WM_TIMER:
        look(window);
        return 0;
    case WM_DRAWCLIPBOARD:
        changes++;
        if (next_viewer) SendMessageA(next_viewer, message, w, l);
        return 0;
    case WM_CHANGECBCHAIN:
        if ((HWND)w == next_viewer) next_viewer = (HWND)l;
        else if (next_viewer) SendMessageA(next_viewer, message, w, l);
        return 0;
    case WM_DESTROY:
        if (!sequence_number) ChangeClipboardChain(window, next_viewer);
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcA(window, message, w, l);
}

static int run(void) {
    WNDCLASSA class = {0};
    HMODULE kernel = GetModuleHandleA("kernel32"), user = GetModuleHandleA("user32");
    HWND window;
    HANDLE thread;
    DWORD thread_id;
    MSG message;
    if (FindWindowA(CLASS_NAME, NULL)) return 1;
    if (ask(HELLO, (void *)VERSION_NUMBER, 0) >= FIRST_ERROR) return 1;
    sequence_number = (GetNumber)GetProcAddress(user, "GetClipboardSequenceNumber");
    console_session = (GetNumber)GetProcAddress(kernel, "WTSGetActiveConsoleSessionId");
    process_session = (ToSession)GetProcAddress(kernel, "ProcessIdToSessionId");
    private_format = RegisterClipboardFormatA("ExcludeClipboardContentFromMonitorProcessing");
    class.lpfnWndProc = on_message;
    class.hInstance = GetModuleHandleA(NULL);
    class.lpszClassName = CLASS_NAME;
    if (!RegisterClassA(&class)) return 1;
    window = CreateWindowExA(0, CLASS_NAME, NAME, WS_POPUP, 0, 0, 0, 0, NULL, NULL,
                             class.hInstance, NULL);
    if (!window) return 1;
    if (!sequence_number) next_viewer = SetClipboardViewer(window);
    known = clipboard_number(); // What was copied before is not for the host.
    SetTimer(window, 1, 250, NULL);
    thread = CreateThread(NULL, 0, receive_files, NULL, 0, &thread_id);
    if (thread) {
        SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL); // The user's programs come first.
        CloseHandle(thread);
    }
    while (GetMessageA(&message, NULL, 0, 0) > 0) DispatchMessageA(&message);
    return 0;
}

// ---- Installing ----

static int say(const char *text, UINT kind) {
    return MessageBoxA(NULL, text, NAME, kind | MB_SETFOREGROUND);
}

static BOOL set_value(const char *key, const char *name, const char *val) {
    HKEY opened;
    LONG result = RegCreateKeyExA(HKEY_LOCAL_MACHINE, key, 0, NULL, 0, KEY_SET_VALUE, NULL,
                                  &opened, NULL);
    if (result) return FALSE;
    result = RegSetValueExA(opened, name, 0, REG_SZ, (const BYTE *)val, lstrlenA(val) + 1);
    RegCloseKey(opened);
    return !result;
}

static void find_folder(char *folder) {
    DWORD size = MAX_PATH - 64, kind = REG_NONE;
    HKEY key;
    LONG result = RegOpenKeyExA(HKEY_LOCAL_MACHINE, CURRENT, 0, KEY_QUERY_VALUE, &key);
    if (!result) {
        result = RegQueryValueExA(key, "ProgramFilesDir", NULL, &kind, (BYTE *)folder, &size);
        RegCloseKey(key);
    }
    if (result || kind != REG_SZ) lstrcpyA(folder, "C:\\Program Files");
    lstrcatA(folder, "\\" NAME);
}

static void find_program(char *program) {
    find_folder(program);
    lstrcatA(program, "\\" FILE_NAME);
}

static void quote(char *command, const char *program, const char *option) {
    lstrcpyA(command, "\"");
    lstrcatA(command, program);
    lstrcatA(command, "\" ");
    lstrcatA(command, option);
}

// Ends the running copy, so that its file can change.
static void stop_running(void) {
    HWND window = FindWindowA(CLASS_NAME, NULL);
    int i;
    if (window) PostMessageA(window, WM_CLOSE, 0, 0);
    for (i = 0; i < 20 && FindWindowA(CLASS_NAME, NULL); i++) Sleep(100);
}

static BOOL install(void) {
    char own[MAX_PATH], program[MAX_PATH], command[MAX_PATH + 32];
    BOOL copied = FALSE;
    int i;
    GetModuleFileNameA(NULL, own, MAX_PATH);
    find_folder(program);
    CreateDirectoryA(program, NULL);
    find_program(program);
    stop_running();
    for (i = 0; i < 20 && !copied; i++) {
        SetFileAttributesA(program, FILE_ATTRIBUTE_NORMAL);
        copied = lstrcmpiA(own, program) == 0 || CopyFileA(own, program, FALSE);
        if (!copied) Sleep(200);
    }
    if (!copied) return FALSE;
    SetFileAttributesA(program, FILE_ATTRIBUTE_NORMAL); // Files on discs are read-only.
    quote(command, program, "/run");
    if (!set_value(RUN_KEY, NAME, command)) return FALSE;
    quote(command, program, "/remove");
    return set_value(REMOVE_KEY, "UninstallString", command)
        && set_value(REMOVE_KEY, "DisplayName", NAME)
        && set_value(REMOVE_KEY, "DisplayVersion", VERSION)
        && set_value(REMOVE_KEY, "Publisher", "AetherVM")
        && set_value(REMOVE_KEY, "DisplayIcon", program);
}

static BOOL uninstall(void) {
    char program[MAX_PATH], folder[MAX_PATH];
    HKEY key;
    LONG result = RegOpenKeyExA(HKEY_LOCAL_MACHINE, RUN_KEY, 0, KEY_SET_VALUE, &key);
    if (result) return FALSE;
    RegDeleteValueA(key, NAME);
    RegCloseKey(key);
    RegDeleteKeyA(HKEY_LOCAL_MACHINE, REMOVE_KEY);
    stop_running();
    find_program(program);
    find_folder(folder);
    // This very program runs from there, so it goes at the next start.
    if (!DeleteFileA(program)) {
        if (!MoveFileExA(program, NULL, MOVEFILE_DELAY_UNTIL_REBOOT)) {
            char name[MAX_PATH];
            if (GetShortPathNameA(program, name, MAX_PATH)) {
                WritePrivateProfileStringA("rename", "NUL", name, "wininit.ini");
            }
        } else {
            MoveFileExA(folder, NULL, MOVEFILE_DELAY_UNTIL_REBOOT);
        }
    }
    RemoveDirectoryA(folder);
    return TRUE;
}

// Whether Windows would ask before this program may change the system.
static BOOL needs_permission(void) {
    const TOKEN_INFORMATION_CLASS elevation = 20;
    DWORD is_elevated = 1, size;
    HANDLE token;
    if (is_old || LOBYTE(LOWORD(GetVersion())) < 6) return FALSE;
    if (OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) {
        GetTokenInformation(token, elevation, &is_elevated, sizeof(is_elevated), &size);
        CloseHandle(token);
    }
    return !is_elevated;
}

// Runs this program again with more rights, and returns whether that went well.
static BOOL run_with_permission(const char *option) {
    typedef BOOL(WINAPI * Execute)(SHELLEXECUTEINFOA *);
    Execute execute = (Execute)GetProcAddress(LoadLibraryA("shell32"), "ShellExecuteExA");
    SHELLEXECUTEINFOA info = {0};
    char own[MAX_PATH];
    DWORD result = 1;
    GetModuleFileNameA(NULL, own, MAX_PATH);
    info.cbSize = sizeof(info);
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = "runas";
    info.lpFile = own;
    info.lpParameters = option;
    info.nShow = SW_SHOWNORMAL;
    if (!execute || !execute(&info) || !info.hProcess) return FALSE;
    WaitForSingleObject(info.hProcess, INFINITE);
    GetExitCodeProcess(info.hProcess, &result);
    CloseHandle(info.hProcess);
    return result == 0;
}

// Starts the installed program, without the rights that the installer may have got.
static BOOL start_installed(void) {
    char program[MAX_PATH], command[MAX_PATH + 32];
    STARTUPINFOA start = {0};
    PROCESS_INFORMATION process;
    start.cb = sizeof(start);
    find_program(program);
    quote(command, program, "/run");
    if (!CreateProcessA(program, command, NULL, NULL, FALSE, 0, NULL, NULL, &start, &process)) {
        return FALSE;
    }
    CloseHandle(process.hThread);
    CloseHandle(process.hProcess);
    return TRUE;
}

static int set_up(BOOL quiet) {
    BOOL done;
    if (ask(HELLO, NULL, 0) >= FIRST_ERROR) {
        if (!quiet) say("AetherVM Tools only works inside a virtual machine of AetherVM.", MB_ICONSTOP);
        return 1;
    }
    if (!quiet && say("Install AetherVM Tools?\n\nText that you copy in this system can then be "
                      "pasted on your computer, and the other way round. Files that you drag into "
                      "this system's window are put on the desktop.",
                      MB_YESNO | MB_ICONQUESTION) != IDYES) {
        return 1;
    }
    done = needs_permission() ? run_with_permission("/install") : install();
    done = done && start_installed();
    if (!quiet) {
        if (done) say("AetherVM Tools is installed. You can eject the disc now.", MB_ICONINFORMATION);
        else say("AetherVM Tools could not be installed. An administrator has to do it.", MB_ICONSTOP);
    }
    return !done;
}

static int take_away(BOOL quiet) {
    BOOL done;
    if (!quiet && say("Remove AetherVM Tools from this system?", MB_YESNO | MB_ICONQUESTION) != IDYES) {
        return 1;
    }
    done = needs_permission() ? run_with_permission("/uninstall") : uninstall();
    if (!quiet) {
        if (done) say("AetherVM Tools was removed.", MB_ICONINFORMATION);
        else say("AetherVM Tools could not be removed. An administrator has to do it.", MB_ICONSTOP);
    }
    return !done;
}

// Whether the command line ends with this option.
static BOOL has_option(const char *option) {
    const char *line = GetCommandLineA();
    int count = lstrlenA(line), size = lstrlenA(option);
    while (count && line[count - 1] == ' ') count--;
    return count > size && CompareStringA(LOCALE_USER_DEFAULT, NORM_IGNORECASE, line + count - size,
                                          size, option, size) == 2;
}

void __stdcall start(void) {
    int result;
    is_old = GetVersion() >> 31;
    SetUnhandledExceptionFilter(on_fault);
    if (has_option("/run")) result = run();
    else if (has_option("/install")) result = !install();
    else if (has_option("/uninstall")) result = !uninstall();
    else if (has_option("/remove")) result = take_away(FALSE);
    else result = set_up(has_option("/quiet"));
    ExitProcess(result);
}
