// SPDX-License-Identifier: GPL-3.0-or-later
// FXMP native in-process adapter; original Dock engine is attributed separately.
#include "App.h"
#include <windows.h>
#include <process.h>
#include <atomic>
#include <chrono>
#include <map>
#include <mutex>
#include <string>
#include <thread>
#include <utility>

extern int WINAPI wWinMain(HINSTANCE, HINSTANCE, PWSTR, int);
namespace {
using namespace std::chrono_literals;
constexpr DWORD kStopMs = 2000;
constexpr size_t kMaxPendingMonitors = 64;

// Process lifetime: a timed-out worker may still unwind after the host exit
// callback. Do not destroy shared state while that thread can access it.
struct Bridge {
    std::timed_mutex lock;
    HANDLE worker = nullptr;
    DWORD worker_id = 0;
    std::atomic<bool> stop_requested{false};
    std::atomic<bool> shutdown_requested{false};
    std::mutex monitor_lock;
    std::map<UINT_PTR, std::wstring> monitors;
    UINT_PTR next_monitor = 0;
};
Bridge& bridge() {
    static Bridge* const instance = new Bridge;
    return *instance;
}
struct FindContext {
    const wchar_t* name;
    HWND result = nullptr;
};
BOOL CALLBACK find_window(HWND hwnd, LPARAM param) {
    auto& context = *reinterpret_cast<FindContext*>(param);
    wchar_t name[64]{};
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    if (pid == GetCurrentProcessId() &&
        GetClassNameW(hwnd, name, 64) && wcscmp(name, context.name) == 0) {
        context.result = hwnd;
        return FALSE;
    }
    return TRUE;
}
HWND own_window(Bridge& b, const wchar_t* name) {
    if (!b.worker || WaitForSingleObject(b.worker, 0) != WAIT_TIMEOUT) return nullptr;
    FindContext context{name};
    EnumThreadWindows(b.worker_id, find_window, reinterpret_cast<LPARAM>(&context));
    return context.result;
}
bool reap_locked(Bridge& b, DWORD timeout) {
    if (!b.worker) return true;
    if (WaitForSingleObject(b.worker, timeout) != WAIT_OBJECT_0) return false;
    CloseHandle(b.worker);
    b.worker = nullptr;
    b.worker_id = 0;
    std::lock_guard<std::mutex> guard(b.monitor_lock);
    b.monitors.clear();
    return true;
}
unsigned __stdcall run_worker(void*) {
    wchar_t args[] = L"--fxmp-mode --fxmp-inprocess";
    try {
        return static_cast<unsigned>(wWinMain(GetModuleHandleW(nullptr), nullptr, args, SW_HIDE));
    } catch (...) {
        return 1;
    }
}
bool start_locked(Bridge& b) {
    if (b.shutdown_requested.load()) return false;
    if (b.worker) reap_locked(b, 0);
    if (b.stop_requested.load() && b.worker) return false;
    if (!b.worker) {
        b.stop_requested.store(false);
        unsigned id = 0;
        const uintptr_t handle = _beginthreadex(nullptr, 0, run_worker, nullptr, 0, &id);
        if (!handle) return false;
        b.worker = reinterpret_cast<HANDLE>(handle);
        b.worker_id = static_cast<DWORD>(id);
    }
    const auto deadline = std::chrono::steady_clock::now() + 2s;
    do {
        if (b.shutdown_requested.load() || b.stop_requested.load()) return false;
        if (own_window(b, L"FxmpDockCtrl")) return true;
        if (reap_locked(b, 0)) return false;
        std::this_thread::sleep_for(10ms);
    } while (std::chrono::steady_clock::now() < deadline);
    // Keep ownership of a slow startup; never join or start a second worker.
    return false;
}
bool send_command(UINT msg, bool start) {
    auto& b = bridge();
    std::unique_lock<std::timed_mutex> guard(b.lock, std::defer_lock);
    if (!guard.try_lock_for(250ms) || b.shutdown_requested.load()) return false;
    if (start && !start_locked(b)) return false;
    const HWND h = own_window(b, L"FxmpDockCtrl");
    // Hide is a no-op if no renderer exists. Never start one on release.
    if (!h) return !start && (!b.worker || reap_locked(b, 0));
    if (b.stop_requested.load()) return false;
    return PostMessageW(h, msg, 0, 0) != FALSE;
}
bool stop(bool terminal) {
    auto& b = bridge();
    if (terminal) b.shutdown_requested.store(true);
    std::unique_lock<std::timed_mutex> guard(b.lock, std::defer_lock);
    if (!guard.try_lock_for(250ms)) return false;
    b.stop_requested.store(true);
    if (reap_locked(b, 0)) return true;
    if (HWND h = own_window(b, L"FxmpDockCtrl")) {
        if (!PostMessageW(h, WM_CLOSE, 0, 0)) return false;
    }
    // A worker still initializing observes the stop flag before its loop.
    // Report timeout without killing a thread or freeing its live state.
    return reap_locked(b, kStopMs);
}
} // namespace

bool dock_bridge_should_stop() {
    auto& b = bridge();
    return b.shutdown_requested.load() || b.stop_requested.load();
}
bool dock_bridge_take_monitor(WPARAM token, std::wstring& value) {
    auto& b = bridge();
    std::lock_guard<std::mutex> guard(b.monitor_lock);
    const auto item = b.monitors.find(token);
    if (item == b.monitors.end()) return false;
    value = std::move(item->second);
    b.monitors.erase(item);
    return !dock_bridge_should_stop();
}

extern "C" bool dock_native_start() {
    auto& b = bridge();
    std::unique_lock<std::timed_mutex> guard(b.lock, std::defer_lock);
    return guard.try_lock_for(250ms) && start_locked(b);
}
extern "C" bool dock_native_show() { return send_command(dk::WM_APP_SHOW, true); }
extern "C" bool dock_native_hide() { return send_command(dk::WM_APP_HIDE, false); }
extern "C" bool dock_native_toggle() { return send_command(dk::WM_APP_TOGGLE, true); }
extern "C" bool dock_native_open_settings() { return send_command(dk::WM_APP_SHOWSETTINGS, true); }
extern "C" bool dock_native_reload_settings() {
    auto& b = bridge();
    std::unique_lock<std::timed_mutex> guard(b.lock, std::defer_lock);
    if (!guard.try_lock_for(250ms) || b.shutdown_requested.load()) return false;
    if (!b.worker || reap_locked(b, 0)) return true;
    if (b.stop_requested.load()) return false;
    const HWND h = own_window(b, L"FxmpDockCtrl");
    return !h || PostMessageW(h, dk::WM_APP_RELOAD_SETTINGS, 0, 0) != FALSE;
}
extern "C" bool dock_native_is_visible() {
    auto& b = bridge();
    std::unique_lock<std::timed_mutex> guard(b.lock, std::defer_lock);
    if (!guard.try_lock_for(250ms)) return false;
    const HWND h = own_window(b, L"DockOverlay");
    return h && IsWindowVisible(h);
}
extern "C" bool dock_native_set_monitor(const wchar_t* value) {
    if (!value) return false;
    auto& b = bridge();
    std::unique_lock<std::timed_mutex> guard(b.lock, std::defer_lock);
    if (!guard.try_lock_for(250ms) || !start_locked(b)) return false;
    const HWND h = own_window(b, L"FxmpDockCtrl");
    if (!h || dock_bridge_should_stop()) return false;
    std::lock_guard<std::mutex> monitor_guard(b.monitor_lock);
    if (b.monitors.size() >= kMaxPendingMonitors) return false;
    do { ++b.next_monitor; } while (!b.next_monitor || b.monitors.count(b.next_monitor));
    const auto token = b.next_monitor;
    try {
        b.monitors.emplace(token, value);
    } catch (...) {
        return false;
    }
    // Post a scalar token with owned data, in the same queue as show/toggle.
    // No synchronous SendMessage or caller-owned pointer crosses the thread.
    if (PostMessageW(h, dk::WM_APP_BRIDGE_MONITOR, token, 0)) return true;
    b.monitors.erase(token);
    return false;
}
extern "C" bool dock_native_stop() { return stop(false); }
extern "C" bool dock_native_shutdown() { return stop(true); }
