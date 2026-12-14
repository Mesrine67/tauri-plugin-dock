// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic Win32 worker: no user files, settings, visible windows or real renderer.
#include "App.h"
#include <windows.h>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <string>

extern "C" bool dock_native_show();
extern "C" bool dock_native_hide();
extern "C" bool dock_native_set_monitor(const wchar_t*);
extern "C" bool dock_native_stop();
extern "C" bool dock_native_shutdown();
bool dock_bridge_should_stop();
bool dock_bridge_take_monitor(WPARAM, std::wstring&);

namespace {
HANDLE allow_start;
HANDLE allow_close;
HANDLE monitor_observed;
std::atomic<int> starts{0};
std::wstring current_monitor; // accessed only on the synthetic worker
LRESULT CALLBACK control(HWND h, UINT msg, WPARAM w, LPARAM l) {
    switch (msg) {
    case dk::WM_APP_BRIDGE_MONITOR:
        dock_bridge_take_monitor(w, current_monitor);
        return 0;
    case dk::WM_APP_SHOW:
        if (current_monitor == L"synthetic-monitor") SetEvent(monitor_observed);
        return 0;
    case WM_CLOSE:
        WaitForSingleObject(allow_close, 10000);
        DestroyWindow(h);
        return 0;
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    default:
        return DefWindowProcW(h, msg, w, l);
    }
}
bool require(bool ok, const char* message) {
    if (!ok) std::fprintf(stderr, "FAIL: %s\n", message);
    return ok;
}
} // namespace

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE, PWSTR, int) {
    ++starts;
    if (WaitForSingleObject(allow_start, 10000) != WAIT_OBJECT_0 ||
        dock_bridge_should_stop()) return 1;
    WNDCLASSW cls{};
    cls.hInstance = instance;
    cls.lpfnWndProc = control;
    cls.lpszClassName = L"FxmpDockCtrl";
    RegisterClassW(&cls);
    current_monitor.clear();
    HWND h = CreateWindowExW(0, cls.lpszClassName, L"synthetic", WS_POPUP,
                             0, 0, 0, 0, nullptr, nullptr, instance, nullptr);
    if (!h) return 1;
    if (dock_bridge_should_stop()) PostMessageW(h, WM_CLOSE, 0, 0);
    MSG msg{};
    while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    return 0;
}

int main() {
    using namespace std::chrono;
    allow_start = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    allow_close = CreateEventW(nullptr, TRUE, TRUE, nullptr);
    monitor_observed = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!require(allow_start && allow_close && monitor_observed, "create events")) return 1;
    if (!require(dock_native_hide() && starts == 0, "hide must not start")) return 1;

    auto before = steady_clock::now();
    if (!require(!dock_native_show(), "slow startup times out")) return 1;
    if (!require(steady_clock::now() - before < seconds(5), "startup wait bounded")) return 1;
    if (!require(starts == 1, "one worker during startup")) return 1;
    SetEvent(allow_start);
    if (!require(dock_native_set_monitor(L"synthetic-monitor"), "queue monitor")) return 1;
    if (!require(dock_native_show(), "show after monitor")) return 1;
    if (!require(WaitForSingleObject(monitor_observed, 3000) == WAIT_OBJECT_0,
                 "monitor delivered before show")) return 1;
    if (!require(starts == 1, "no competing worker")) return 1;

    ResetEvent(allow_close);
    before = steady_clock::now();
    if (!require(!dock_native_stop(), "hung close reports failure")) return 1;
    if (!require(steady_clock::now() - before < seconds(5), "shutdown wait bounded")) return 1;
    if (!require(!dock_native_show() && starts == 1, "no restart while stopping")) return 1;
    SetEvent(allow_close);
    if (!require(dock_native_stop(), "reap worker after it exits")) return 1;
    if (!require(dock_native_hide() && starts == 1, "hide after stop stays idle")) return 1;
    if (!require(dock_native_show() && starts == 2, "ordinary close allows restart")) return 1;
    if (!require(dock_native_shutdown(), "terminal shutdown")) return 1;
    if (!require(!dock_native_show() && starts == 2, "terminal shutdown prevents restart")) return 1;
    CloseHandle(allow_start);
    CloseHandle(allow_close);
    CloseHandle(monitor_observed);
    std::puts("PASS: synthetic native lifecycle, monitor ordering and deadlines");
    return 0;
}
