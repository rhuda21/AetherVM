// AetherVM Tools for Windows, which runs inside a virtual machine. It installs itself, and then
// shares copied text with the computer that the machine runs on, receives files from it, and connects
// a folder of it as a network drive.
//
// It is meant for Windows 95 and everything newer. So it is a 32-bit program without a C library,
// and it looks up the functions that Windows 95 lacks when it runs. The other end of the channel is
// `crates/aethervm-core/src/devices/tools.rs`.

#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <shellapi.h>
#include <winnetwk.h>

#define NAME "AetherVM Tools"
#define VERSION "1.4"
#define VERSION_NUMBER 5 // For AetherVM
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
#define SHARED_NAME 8
#define CONNECT 9
#define SEND 10
#define RECEIVE 11
#define DISCONNECT 12
#define SCREEN_SIZE 13
#define NO_MEMORY 0xFFFFFFFF
#define NO_HOST 0xFFFFFFFE
#define WAIT 0xFFFFFFFC
#define IDLE 0xFFFFFFFA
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

// ---- The shared folder ----
//
// AetherVM answers as a web folder (WebDAV), which Windows can connect as a network drive. This
// only takes the connections of Windows' own client and passes the bytes on.

#define WEB_PORT 80 // Windows XP knows no other.
#define OWN_PORT 5658
#define LINK_PIECE (64 << 10)

static struct {
    int(WSAAPI *start)(WORD, WSADATA *);
    SOCKET(WSAAPI *make)(int, int, int);
    int(WSAAPI *bind)(SOCKET, const struct sockaddr *, int);
    int(WSAAPI *listen)(SOCKET, int);
    SOCKET(WSAAPI *accept)(SOCKET, struct sockaddr *, int *);
    int(WSAAPI *set)(SOCKET, int, int, const char *, int);
    int(WSAAPI *select)(int, fd_set *, fd_set *, fd_set *, const struct timeval *);
    int(WSAAPI *receive)(SOCKET, char *, int, int);
    int(WSAAPI *send)(SOCKET, const char *, int, int);
    int(WSAAPI *close)(SOCKET);
} net;
static DWORD(WINAPI *add_connection)(NETRESOURCEW *, const WCHAR *, const WCHAR *, DWORD);
static DWORD(WINAPI *cancel_connection)(const WCHAR *, DWORD, BOOL);
static DWORD(WINAPI *get_connection)(const WCHAR *, WCHAR *, DWORD *);
static SOCKET listeners[2] = {INVALID_SOCKET, INVALID_SOCKET}; // IPv4 and IPv6
static WCHAR drive[3]; // Such as "Z:", or empty

// Whether something has arrived within this time. Takes those sockets out that have nothing.
static BOOL has_arrived(fd_set *sockets, int milliseconds) {
    struct timeval time;
    time.tv_sec = milliseconds / 1000;
    time.tv_usec = milliseconds % 1000 * 1000;
    return net.select(0, sockets, NULL, NULL, &time) > 0;
}

static BOOL send_all(SOCKET socket, const char *data, int size) {
    while (size > 0) {
        int count = net.send(socket, data, size, 0);
        if (count <= 0) return FALSE;
        data += count;
        size -= count;
    }
    return TRUE;
}

// Passes everything on in both directions until one side ends the connection.
static DWORD WINAPI pass_on(void *parameter) {
    SOCKET socket = (SOCKET)parameter;
    char *out = VirtualAlloc(NULL, 2 * LINK_PIECE, MEM_COMMIT, PAGE_READWRITE), *in = out + LINK_PIECE;
    DWORD link = out ? ask(CONNECT, NULL, 0) : 0, waiting = 0, quiet = 0;
    BOOL is_idle = FALSE, goes_on = link && link < FIRST_ERROR;
    const int at_once = 1;
    net.set(socket, IPPROTO_TCP, TCP_NODELAY, (const char *)&at_once, sizeof(at_once));
    while (goes_on) {
        BOOL has_moved = FALSE;
        DWORD answer;
        if (!waiting) {
            fd_set sockets;
            sockets.fd_count = 1;
            sockets.fd_array[0] = socket;
            if (has_arrived(&sockets, is_idle ? 1000 : 0)) {
                int count = net.receive(socket, out, LINK_PIECE, 0);
                if (count <= 0) break;
                waiting = count;
            }
        }
        if (waiting) {
            answer = ask(SEND | link << 16, out, waiting);
            if (!answer) {
                waiting = 0;
                has_moved = TRUE;
            } else if (answer != WAIT) break;
        }
        answer = ask(RECEIVE | link << 16, in, LINK_PIECE);
        is_idle = answer == IDLE && !waiting;
        if (answer && answer < FIRST_ERROR) {
            has_moved = TRUE;
            goes_on = send_all(socket, in, answer);
        } else if (answer != WAIT && answer != IDLE) break;
        quiet = has_moved || is_idle ? 0 : quiet + 1;
        if (quiet) Sleep(quiet > 1000); // A real pause takes up to 16 ms, longer than most answers.
    }
    if (link && link < FIRST_ERROR) ask(DISCONNECT | link << 16, NULL, 0);
    net.close(socket);
    if (out) VirtualFree(out, 0, MEM_RELEASE);
    return 0;
}

static DWORD WINAPI accept_all(void *unused) {
    (void)unused;
    for (;;) {
        fd_set sockets;
        u_int i;
        sockets.fd_count = 0;
        for (i = 0; i < 2; i++) {
            if (listeners[i] != INVALID_SOCKET) sockets.fd_array[sockets.fd_count++] = listeners[i];
        }
        if (!has_arrived(&sockets, 60000)) continue;
        for (i = 0; i < sockets.fd_count; i++) {
            SOCKET socket = net.accept(sockets.fd_array[i], NULL, NULL);
            DWORD id;
            HANDLE thread;
            if (socket == INVALID_SOCKET) {
                Sleep(100);
                continue;
            }
            thread = CreateThread(NULL, 0, pass_on, (void *)socket, 0, &id);
            if (thread) CloseHandle(thread);
            else net.close(socket);
        }
    }
}

// Only programs in this very system can reach it.
static SOCKET listen_at(const struct sockaddr *address, int size) {
    SOCKET socket = net.make(address->sa_family, SOCK_STREAM, IPPROTO_TCP);
    const int alone = 1;
    if (socket == INVALID_SOCKET) return socket;
    net.set(socket, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, (const char *)&alone, sizeof(alone));
    if (!net.bind(socket, address, size) && !net.listen(socket, SOMAXCONN)) return socket;
    net.close(socket);
    return INVALID_SOCKET;
}

static WORD swap(WORD number) {
    return (WORD)(number << 8 | number >> 8);
}

static BOOL listen_on(WORD port) {
    struct sockaddr_in v4 = {0};
    struct sockaddr_in6 v6 = {0};
    v4.sin_family = AF_INET;
    v4.sin_port = swap(port);
    v4.sin_addr.s_addr = 0x0100007F; // 127.0.0.1
    listeners[0] = listen_at((struct sockaddr *)&v4, sizeof(v4));
    if (listeners[0] == INVALID_SOCKET) return FALSE;
    // Windows tries this one first and loses time if nobody is there.
    v6.sin6_family = AF_INET6;
    v6.sin6_port = v4.sin_port;
    v6.sin6_addr.s6_addr[15] = 1;
    listeners[1] = listen_at((struct sockaddr *)&v6, sizeof(v6));
    return TRUE;
}

// Gets everything ready that Windows needs, and returns the port, or 0 if that cannot work.
static WORD open_port(void) {
    HMODULE sockets = LoadLibraryA("ws2_32"), networks = LoadLibraryA("mpr");
    BOOL is_xp = LOBYTE(LOWORD(GetVersion())) < 6;
    WORD port = is_xp ? WEB_PORT : OWN_PORT, last = is_xp ? WEB_PORT : OWN_PORT + 20;
    DWORD id, i;
    HANDLE thread;
    WSADATA data;
    // In the order of `net`
    static const char *names[] = {"WSAStartup", "socket", "bind", "listen", "accept", "setsockopt",
                                  "select", "recv", "send", "closesocket"};
    if (!sockets || !networks) return 0;
    for (i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
        FARPROC found = GetProcAddress(sockets, names[i]);
        if (!found) return 0;
        ((FARPROC *)&net)[i] = found;
    }
    *(FARPROC *)&add_connection = GetProcAddress(networks, "WNetAddConnection2W");
    *(FARPROC *)&cancel_connection = GetProcAddress(networks, "WNetCancelConnection2W");
    *(FARPROC *)&get_connection = GetProcAddress(networks, "WNetGetConnectionW");
    if (!add_connection || !cancel_connection || !get_connection) return 0;
    if (net.start(MAKEWORD(2, 2), &data)) return 0;
    // Somebody else may be signed in and have one too.
    while (!listen_on(port)) {
        if (port++ == last) return 0;
    }
    thread = CreateThread(NULL, 0, accept_all, NULL, 0, &id);
    if (!thread) return 0;
    CloseHandle(thread);
    return port;
}

static void append(WCHAR *text, const char *more) {
    int at = length(text);
    while (*more) text[at++] = *more++;
    text[at] = 0;
}

static BOOL is_same(const WCHAR *one, const WCHAR *other) {
    while (*one && *one == *other) one++, other++;
    return *one == *other;
}

// Connects the folder to the last free letter. It may be there already, from before this program
// was started again.
static BOOL connect_drive(const WCHAR *name, WORD port) {
    static WCHAR remote[MAX_PATH + 64], other[MAX_PATH + 64];
    NETRESOURCEW resource = {0};
    DWORD drives = GetLogicalDrives(), size;
    WCHAR letter[3] = L"Z:", free[3] = L"";
    char number[16];
    remote[0] = 0;
    append(remote, "\\\\localhost");
    if (port != WEB_PORT) {
        wsprintfA(number, "@%d\\DavWWWRoot", port);
        append(remote, number);
    }
    append(remote, "\\");
    memcpy(remote + length(remote), name, (length(name) + 1) * sizeof(WCHAR));
    for (; letter[0] > 'C'; letter[0]--) {
        size = MAX_PATH;
        if (!get_connection(letter, other, &size)) {
            if (is_same(other, remote)) {
                memcpy(drive, letter, sizeof(drive));
                return TRUE;
            }
        } else if (!(drives >> (letter[0] - 'A') & 1) && !free[0]) {
            memcpy(free, letter, sizeof(free));
        }
    }
    if (!free[0]) return FALSE;
    resource.dwType = RESOURCETYPE_DISK;
    resource.lpLocalName = free;
    resource.lpRemoteName = remote;
    if (add_connection(&resource, NULL, NULL, CONNECT_TEMPORARY)) return FALSE;
    memcpy(drive, free, sizeof(drive));
    return TRUE;
}

static void disconnect_drive(void) {
    if (drive[0]) cancel_connection(drive, 0, TRUE);
    drive[0] = 0;
}

static DWORD WINAPI keep_drive(void *unused) {
    static WCHAR name[MAX_PATH + 1], now[MAX_PATH + 1];
    WORD port = 0;
    DWORD pause = 1000;
    (void)unused;
    for (;;) {
        DWORD size;
        Sleep(pause);
        pause = 1000;
        if (!drive[0] && !is_in_front()) continue;
        memset(now, 0, sizeof(now));
        size = ask(SHARED_NAME, now, MAX_PATH * sizeof(WCHAR));
        if (size >= FIRST_ERROR) continue;
        if (drive[0] && !is_same(name, now)) disconnect_drive();
        if (!size || drive[0]) continue;
        if (!port) port = open_port(); // Networks may come up later.
        memcpy(name, now, sizeof(name));
        if (!port || !connect_drive(name, port)) pause = 5000;
    }
}

// ---- The screen ----

typedef LONG(WINAPI *DriverCall)(void *);
typedef struct {
    HDC screen;
    DWORD adapter;
    LUID id;
    DWORD source;
} OpenAdapter;
typedef struct {
    DWORD adapter, device, type, flags;
    void *data;
    DWORD size, context;
} DriverQuestion;
typedef struct {
    DWORD adapter;
    void *data;
    DWORD size;
} ScreenMessage;

// What VMware's driver understands, as its own Tools were seen to use it
#define START_CHANGE 11 // With an event of this program, which it insists on
#define END_CHANGE 12
#define SET_SCREENS 24 // Only the newer driver

static BOOL ask_driver(DriverCall escape, DWORD adapter, DWORD *data, DWORD size) {
    DriverQuestion question = {0};
    question.adapter = adapter;
    question.data = data;
    question.size = size;
    return escape(&question) >= 0;
}

typedef enum { OTHER_DRIVER, VISTA_DRIVER, NEW_DRIVER, EITHER_DRIVER } Driver;
typedef LONG(WINAPI *ToVersion)(OSVERSIONINFOW *);

// Which of VMware's drivers this is. Nobody has looked at the one in Windows 7 yet, which should be
// like one of the others, nor at the one in Windows 8.
static Driver find_driver(void) {
    static const char wanted[] = "VMware SVGA 3D";
    DISPLAY_DEVICEA card = {0};
    OSVERSIONINFOW version = {0};
    // Unlike GetVersion, this does not call newer versions Windows 8.
    ToVersion to_version = (ToVersion)GetProcAddress(GetModuleHandleA("ntdll.dll"), "RtlGetVersion");
    Driver driver = OTHER_DRIVER;
    DWORD i;
    version.dwOSVersionInfoSize = sizeof(version);
    if (!to_version || to_version(&version) < 0) return OTHER_DRIVER;
    if (version.dwMajorVersion == 6 && version.dwMinorVersion == 0) driver = VISTA_DRIVER;
    if (version.dwMajorVersion == 6 && version.dwMinorVersion == 1) driver = EITHER_DRIVER;
    if (version.dwMajorVersion >= 10) driver = NEW_DRIVER;
    if (driver == OTHER_DRIVER) return OTHER_DRIVER;
    card.cb = sizeof(card);
    for (i = 0; EnumDisplayDevicesA(NULL, i, &card, 0); i++) {
        if (!(card.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE)) continue;
        card.DeviceString[sizeof(wanted) - 1] = 0;
        return lstrcmpiA(card.DeviceString, wanted) ? OTHER_DRIVER : driver;
    }
    return OTHER_DRIVER;
}

static DEVMODEA find_mode(DWORD width, DWORD height, DWORD bits);

static BOOL change_screen(DEVMODEA *mode) {
    mode->dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    return ChangeDisplaySettingsA(mode, 0) == DISP_CHANGE_SUCCESSFUL;
}

// Tells the driver in Windows Vista the size of the first and only screen.
static BOOL tell_vista_driver(HMODULE gdi, DWORD adapter, DWORD width, DWORD height) {
    DriverCall tell = (DriverCall)GetProcAddress(gdi, "D3DKMTInvalidateActiveVidPn");
    DWORD sizes[6] = {1, 0, 0, 0, 60000, 32}; // 60 Hz in thousandths, and the bits per pixel
    ScreenMessage message;
    sizes[2] = width;
    sizes[3] = height;
    message.adapter = adapter;
    message.data = sizes;
    message.size = sizeof(sizes);
    return tell && tell(&message) >= 0;
}

// Tells the driver in Windows 10 and 11 the same. The numbers without a name were always like this.
static BOOL tell_new_driver(HMODULE gdi, DriverCall escape, DWORD adapter, DWORD width, DWORD height) {
    DriverCall look_again = (DriverCall)GetProcAddress(gdi, "D3DKMTPollDisplayChildren");
    DWORD screens[90] = {SET_SCREENS, sizeof(screens) - 8, 2, 2, 1}, poll[2] = {0, 0x11};
    screens[6] = (DWORD)FindWindowA(CLASS_NAME, NULL);
    screens[8] = 0x101;
    screens[15] = screens[16] = screens[17] = screens[18] = 1;
    screens[19] = width;
    screens[20] = height;
    screens[23] = 32; // Bits per pixel
    screens[24] = 60; // Hz
    if (!look_again || !ask_driver(escape, adapter, screens, sizeof(screens))) return FALSE;
    poll[0] = adapter;
    look_again(poll);
    return TRUE;
}

// Has VMware's driver know a size that is not in its list, in place of the last one, and changes to
// it. The driver must have an event meanwhile: Windows crashed once when it had none.
static BOOL set_size_with(Driver driver, DWORD width, DWORD height, DWORD bits) {
    HMODULE gdi = GetModuleHandleA("gdi32.dll");
    DriverCall open, escape, close;
    OpenAdapter adapter = {0};
    DWORD start[6] = {START_CHANGE, 16}, end[2] = {END_CHANGE}, start_size = sizeof(start);
    HANDLE event;
    BOOL done = FALSE;
    if (!gdi) return FALSE;
    open = (DriverCall)GetProcAddress(gdi, "D3DKMTOpenAdapterFromHdc");
    escape = (DriverCall)GetProcAddress(gdi, "D3DKMTEscape");
    close = (DriverCall)GetProcAddress(gdi, "D3DKMTCloseAdapter");
    if (!open || !escape || !close) return FALSE;
    event = CreateEventA(NULL, FALSE, FALSE, NULL);
    if (!event) return FALSE;
    start[2] = (DWORD)event;
    if (driver == NEW_DRIVER) {
        start[1] = 8;
        start_size = 16;
    }
    adapter.screen = GetDC(NULL);
    if (open(&adapter) >= 0) {
        if (ask_driver(escape, adapter.adapter, start, start_size)) {
            BOOL told = driver == NEW_DRIVER
                ? tell_new_driver(gdi, escape, adapter.adapter, width, height)
                : tell_vista_driver(gdi, adapter.adapter, width, height);
            int i;
            // Windows puts it into its list a moment later.
            for (i = 0; told && i < 20 && !done; i++) {
                DEVMODEA mode = find_mode(width, height, bits);
                done = mode.dmPelsWidth == width && mode.dmPelsHeight == height
                    && change_screen(&mode);
                if (!done) Sleep(50);
            }
            ask_driver(escape, adapter.adapter, end, sizeof(end));
        }
        close(&adapter.adapter);
    }
    ReleaseDC(NULL, adapter.screen);
    CloseHandle(event);
    return done;
}

static BOOL set_new_size(DWORD width, DWORD height, DWORD bits) {
    Driver driver = find_driver();
    if (driver == OTHER_DRIVER) return FALSE;
    if (driver != EITHER_DRIVER) return set_size_with(driver, width, height, bits);
    // The newer driver was seen to refuse the older request without harm. Nobody knows what the older
    // driver does with the newer request.
    return set_size_with(VISTA_DRIVER, width, height, bits)
        || set_size_with(NEW_DRIVER, width, height, bits);
}

// Finds this size among those that the graphics driver knows, or the largest one below it.
static DEVMODEA find_mode(DWORD width, DWORD height, DWORD bits) {
    DEVMODEA mode = {0}, best = {0};
    DWORD i;
    mode.dmSize = sizeof(mode);
    for (i = 0; EnumDisplaySettingsA(NULL, i, &mode); i++) {
        if (mode.dmPelsWidth <= width && mode.dmPelsHeight <= height && mode.dmBitsPerPel == bits
            && mode.dmPelsWidth * mode.dmPelsHeight > best.dmPelsWidth * best.dmPelsHeight) best = mode;
    }
    return best;
}

// Changes the screen to the size of AetherVM's window, or the largest one below that which the
// graphics driver knows. Once the user signs out, Windows goes back to the size in its settings.
static void resize_screen(void) {
    static DWORD asked; // The last size that was wanted
    DEVMODEA now = {0}, best;
    DWORD wanted = ask(SCREEN_SIZE, NULL, 0), width = HIWORD(wanted), height = LOWORD(wanted);
    if (wanted >= FIRST_ERROR || wanted == asked) return;
    asked = wanted;
    now.dmSize = sizeof(now);
    if (!wanted || !EnumDisplaySettingsA(NULL, ENUM_CURRENT_SETTINGS, &now)) return;
    if (width == now.dmPelsWidth && height == now.dmPelsHeight) return;
    best = find_mode(width, height, now.dmBitsPerPel);
    if ((best.dmPelsWidth != width || best.dmPelsHeight != height)
        && set_new_size(width, height, now.dmBitsPerPel)) return;
    if (!best.dmPelsWidth) return;
    if (best.dmPelsWidth == now.dmPelsWidth && best.dmPelsHeight == now.dmPelsHeight) return;
    change_screen(&best);
}

static LRESULT CALLBACK on_message(HWND window, UINT message, WPARAM w, LPARAM l) {
    switch (message) {
    case WM_TIMER:
        look(window);
        if (is_in_front()) resize_screen();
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

// Starts something that the user's programs go before.
static void start_thread(LPTHREAD_START_ROUTINE function) {
    DWORD id;
    HANDLE thread = CreateThread(NULL, 0, function, NULL, 0, &id);
    if (!thread) return;
    SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL);
    CloseHandle(thread);
}

static int run(void) {
    WNDCLASSA class = {0};
    HMODULE kernel = GetModuleHandleA("kernel32"), user = GetModuleHandleA("user32");
    HWND window;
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
    start_thread(receive_files);
    if (!is_old) start_thread(keep_drive); // Older ones cannot connect web folders.
    while (GetMessageA(&message, NULL, 0, 0) > 0) DispatchMessageA(&message);
    disconnect_drive();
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

// What Windows' client for web folders needs: to start with Windows, and to take files and lists
// of any size. Keeps the old numbers for uninstalling.
#define CLIENT_KEY "SYSTEM\\CurrentControlSet\\Services\\WebClient"
#define OWN_KEY "SOFTWARE\\" NAME
static const struct {
    const char *key, *name;
    DWORD number;
} client_settings[] = {
    {CLIENT_KEY, "Start", 2},
    {CLIENT_KEY "\\Parameters", "FileSizeLimitInBytes", 0xFFFFFFFF},
    {CLIENT_KEY "\\Parameters", "FileAttributesLimitInBytes", 10000000},
};

static BOOL read_number(const char *key, const char *name, DWORD *number) {
    DWORD size = sizeof(*number), kind = REG_NONE;
    HKEY opened;
    LONG result = RegOpenKeyExA(HKEY_LOCAL_MACHINE, key, 0, KEY_QUERY_VALUE, &opened);
    if (result) return FALSE;
    result = RegQueryValueExA(opened, name, NULL, &kind, (BYTE *)number, &size);
    RegCloseKey(opened);
    return !result && kind == REG_DWORD;
}

static BOOL write_number(const char *key, const char *name, DWORD number) {
    HKEY opened;
    LONG result = RegCreateKeyExA(HKEY_LOCAL_MACHINE, key, 0, NULL, 0, KEY_SET_VALUE, NULL,
                                  &opened, NULL);
    if (result) return FALSE;
    result = RegSetValueExA(opened, name, 0, REG_DWORD, (const BYTE *)&number, sizeof(number));
    RegCloseKey(opened);
    return !result;
}

// Starts the client again, so that it reads its settings.
static void restart_client(void) {
    HMODULE services = LoadLibraryA("advapi32");
    SC_HANDLE(WINAPI *open_manager)(const char *, const char *, DWORD);
    SC_HANDLE(WINAPI *open_service)(SC_HANDLE, const char *, DWORD);
    BOOL(WINAPI *control)(SC_HANDLE, DWORD, SERVICE_STATUS *);
    BOOL(WINAPI *start_service)(SC_HANDLE, DWORD, const char **);
    BOOL(WINAPI *close)(SC_HANDLE);
    SC_HANDLE manager, service;
    SERVICE_STATUS status;
    int i;
    *(FARPROC *)&open_manager = GetProcAddress(services, "OpenSCManagerA");
    *(FARPROC *)&open_service = GetProcAddress(services, "OpenServiceA");
    *(FARPROC *)&control = GetProcAddress(services, "ControlService");
    *(FARPROC *)&start_service = GetProcAddress(services, "StartServiceA");
    *(FARPROC *)&close = GetProcAddress(services, "CloseServiceHandle");
    if (!open_manager || !open_service || !control || !start_service || !close) return;
    manager = open_manager(NULL, NULL, SC_MANAGER_CONNECT);
    if (!manager) return;
    service = open_service(manager, "WebClient", SERVICE_START | SERVICE_STOP);
    if (service) {
        control(service, SERVICE_CONTROL_STOP, &status);
        for (i = 0; i < 50 && !start_service(service, 0, NULL); i++) Sleep(100);
        close(service);
    }
    close(manager);
}

static void prepare_client(void) {
    DWORD old, i;
    BOOL has_changed = FALSE;
    if (is_old || !read_number(CLIENT_KEY, "Start", &old)) return; // There is none.
    for (i = 0; i < sizeof(client_settings) / sizeof(client_settings[0]); i++) {
        const char *key = client_settings[i].key, *name = client_settings[i].name;
        DWORD number = client_settings[i].number, kept;
        if (!read_number(key, name, &old) || old == number) continue;
        if (!read_number(OWN_KEY, name, &kept)) write_number(OWN_KEY, name, old);
        has_changed |= write_number(key, name, number);
    }
    if (has_changed) restart_client();
}

static void restore_client(void) {
    DWORD old, i;
    for (i = 0; i < sizeof(client_settings) / sizeof(client_settings[0]); i++) {
        if (read_number(OWN_KEY, client_settings[i].name, &old)) {
            write_number(client_settings[i].key, client_settings[i].name, old);
        }
    }
    RegDeleteKeyA(HKEY_LOCAL_MACHINE, OWN_KEY);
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
    prepare_client();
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
    restore_client();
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
                      "this system's window are put on the desktop.\n\nA folder that you choose in "
                      "AetherVM's settings appears here as a network drive. For that, Windows' "
                      "WebClient service is switched on and its limit for large files is raised.",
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
