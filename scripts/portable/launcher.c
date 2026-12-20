/*
 * RisuAI NodeOnly — Windows portable launcher
 * Compiled with: gcc -municode -O2 -o RisuAI.exe launcher.c launcher.res -lshell32
 * Note: -municode already defines UNICODE and _UNICODE
 */
#include <windows.h>
#include <errno.h>
#include <shellapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

static void wait_for_enter(void) {
    wprintf(L"Press Enter to exit...\n");
    fflush(stdout);
    (void)getwchar();
}

static BOOL WINAPI console_ctrl_handler(DWORD ctrl_type) {
    if (ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT) {
        return TRUE;
    }
    return FALSE;
}

int wmain(void) {
    WCHAR dir[MAX_PATH], buf[MAX_PATH + 32], cmd[MAX_PATH * 3 + 64], port[16];

    /* Determine portable root (directory containing this exe) */
    DWORD len = GetModuleFileNameW(NULL, dir, MAX_PATH);
    if (len == 0 || len >= MAX_PATH) {
        wprintf(L"[Error] Failed to resolve executable path.\n");
        wait_for_enter();
        return 1;
    }
    WCHAR *sep = wcsrchr(dir, L'\\');
    if (!sep) {
        wprintf(L"[Error] Failed to resolve executable directory.\n");
        wait_for_enter();
        return 1;
    }
    if ((sep == dir + 2 && dir[1] == L':') ||
        (wcsncmp(dir, L"\\\\?\\", 4) == 0 && sep == dir + 6 && dir[5] == L':')) {
        sep[1] = L'\0';
    } else {
        *sep = L'\0';
    }
    size_t dirLen = wcslen(dir);
    const WCHAR *joinSep = (dirLen > 0 && dir[dirLen - 1] == L'\\') ? L"" : L"\\";

    SetConsoleTitleW(L"PocketRisu");
    if (!SetCurrentDirectoryW(dir)) {
        wprintf(L"[Error] Failed to set working directory (error %lu).\n",
                GetLastError());
        wait_for_enter();
        return 1;
    }

    /* PORT: honour valid existing env var (1-65535, no leading zeros), default to 6001 */
    DWORD portLen = GetEnvironmentVariableW(L"PORT", port, 16);
    int validPort = (portLen > 0 && portLen <= 5 && port[0] != L'0');
    if (validPort) {
        for (DWORD i = 0; i < portLen; i++) {
            if (port[i] < L'0' || port[i] > L'9') {
                validPort = 0;
                break;
            }
        }
        if (validPort) {
            errno = 0;
            unsigned long parsedPort = wcstoul(port, NULL, 10);
            if (errno != 0 || parsedPort == 0 || parsedPort > 65535) validPort = 0;
        }
    }
    if (!validPort) wcscpy(port, L"6001");
    SetEnvironmentVariableW(L"PORT", port);

    /* Verify bin\node.exe exists */
    size_t bufCap = sizeof(buf) / sizeof(buf[0]);
    int n = swprintf(buf, bufCap, L"%ls%lsbin\\node.exe", dir, joinSep);
    if (n < 0 || (size_t)n >= bufCap) {
        wprintf(L"[Error] Executable path is too long.\n");
        wait_for_enter();
        return 1;
    }
    DWORD attrs = GetFileAttributesW(buf);
    if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_DIRECTORY)) {
        wprintf(L"[Error] bin\\node.exe not found.\n");
        wait_for_enter();
        return 1;
    }

    SetConsoleCtrlHandler(console_ctrl_handler, TRUE);

    /* Launch: bin\node.exe server\node\server.cjs */
    size_t cmdCap = sizeof(cmd) / sizeof(cmd[0]);
    n = swprintf(cmd, cmdCap,
                 L"\"%ls%lsbin\\node.exe\" \"%ls%lsserver\\node\\server.cjs\"",
                 dir, joinSep, dir, joinSep);
    if (n < 0 || (size_t)n >= cmdCap) {
        wprintf(L"[Error] Launch command line is too long.\n");
        wait_for_enter();
        return 1;
    }

    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    ZeroMemory(&si, sizeof(si));
    si.cb = sizeof(si);
    ZeroMemory(&pi, sizeof(pi));

    if (!CreateProcessW(buf, cmd, NULL, NULL, TRUE, 0, NULL, dir, &si, &pi)) {
        wprintf(L"[Error] Failed to start server (error %lu).\n",
                GetLastError());
        wait_for_enter();
        return 1;
    }

    if (WaitForSingleObject(pi.hProcess, 1000) == WAIT_TIMEOUT) {
        /* Open default browser once the server survives initial startup */
        n = swprintf(buf, bufCap, L"http://localhost:%ls", port);
        if (n >= 0 && (size_t)n < bufCap) {
            ShellExecuteW(NULL, L"open", buf, NULL, NULL, SW_SHOWNORMAL);
        }
        WaitForSingleObject(pi.hProcess, INFINITE);
    }

    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);

    wait_for_enter();
    return 0;
}
