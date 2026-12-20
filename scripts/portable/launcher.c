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

int wmain(void) {
    WCHAR dir[MAX_PATH], buf[MAX_PATH], cmd[MAX_PATH * 3], port[16];

    /* Determine portable root (directory containing this exe) */
    GetModuleFileNameW(NULL, dir, MAX_PATH);
    WCHAR *sep = wcsrchr(dir, L'\\');
    if (sep) *sep = L'\0';

    SetConsoleTitleW(L"RisuAI NodeOnly");
    SetCurrentDirectoryW(dir);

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

    /* Verify bin\node.exe exists and is a regular file */
    wsprintfW(buf, L"%s\\bin\\node.exe", dir);
    DWORD attrs = GetFileAttributesW(buf);
    if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_DIRECTORY)) {
        wprintf(L"[Error] bin\\node.exe not found.\n");
        system("pause");
        return 1;
    }

    /* Open default browser */
    WCHAR url[64];
    wsprintfW(url, L"http://localhost:%s", port);
    ShellExecuteW(NULL, L"open", url, NULL, NULL, SW_SHOWNORMAL);

    /* Launch: bin\node.exe server\node\server.cjs */
    wsprintfW(cmd, L"\"%s\\bin\\node.exe\" \"%s\\server\\node\\server.cjs\"",
              dir, dir);

    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    ZeroMemory(&si, sizeof(si));
    si.cb = sizeof(si);
    ZeroMemory(&pi, sizeof(pi));

    if (!CreateProcessW(buf, cmd, NULL, NULL, TRUE, 0, NULL, dir, &si, &pi)) {
        wprintf(L"[Error] Failed to start server (error %lu).\n",
                GetLastError());
        system("pause");
        return 1;
    }

    WaitForSingleObject(pi.hProcess, INFINITE);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);

    system("pause");
    return 0;
}
