// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Dolu <https://github.com/DoluTattoo>

#include "App.h"
#include "Common.h"
#include "FolderModel.h"
#include "KeyboardHook.h"
#include "OverlayWindow.h"
#include "Settings.h"
#include "UpdateChecker.h"

#include <commctrl.h>
#include <shlobj.h>

#ifdef FXMP_DOCK_INPROCESS_BRIDGE
bool dock_bridge_should_stop();
bool dock_bridge_take_monitor(WPARAM token, std::wstring& value);
#endif

#define IDM_SETTINGS 1001
#define IDM_EXIT     1002

namespace
{
// Coalesces a burst of file-system change notifications into a single refresh.
constexpr UINT_PTR kFolderRefreshTimer = 1;

LRESULT CALLBACK CtrlProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam)
{
    auto* app = reinterpret_cast<App*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));

    switch (msg)
    {
#ifdef FXMP_DOCK_INPROCESS_BRIDGE
    case dk::WM_APP_BRIDGE_MONITOR:
        if (app && app->integratedMode && app->overlay)
        {
            std::wstring value;
            if (dock_bridge_take_monitor(wParam, value))
                app->overlay->SetMonitorId(value);
        }
        return 0;
#endif

    case WM_COPYDATA:
        if (app && app->overlay)
        {
            const auto* data = reinterpret_cast<const COPYDATASTRUCT*>(lParam);
            if (data && data->dwData == dk::WM_FXMP_SET_MONITOR && data->lpData)
                app->overlay->SetMonitorId(static_cast<const wchar_t*>(data->lpData));
        }
        return TRUE;

    case dk::WM_APP_RELOAD_SETTINGS:
        if (app && app->model && app->overlay)
        {
            Settings updated = LoadSettings();
            const bool folderChanged = !updated.folder.empty() &&
                updated.folder != app->model->FolderPath();
            app->settings = updated;
            if (folderChanged)
                app->SetFolder(updated.folder);
            app->ApplyAll();
            if (app->PreviewActive())
                app->LayoutPreview();
            else
                app->overlay->RelayoutIfVisible();
            app->overlay->RerenderIfVisible();
        }
        return 0;

    case dk::WM_APP_SHOW:
        if (app && app->overlay && !app->PreviewActive())
            app->overlay->Show();
        return 0;

    case dk::WM_APP_HIDE:
        if (app && app->overlay && !app->PreviewActive())
            app->overlay->Hide();
        return 0;

    case dk::WM_APP_TOGGLE:
        if (app && app->overlay && !app->PreviewActive())
        {
            if (app->overlay->IsVisible())
                app->overlay->Hide();
            else
                app->overlay->Show();
        }
        return 0;

    case dk::WM_APP_SHOWSETTINGS:
        if (app)
            app->ShowSettings();
        return 0;

    case dk::WM_APP_ICONS_READY:
        if (app)
            app->OnIconsReady(reinterpret_cast<IconBatch*>(lParam));
        else
            delete reinterpret_cast<IconBatch*>(lParam);
        return 0;

    case dk::WM_APP_UPDATE_READY:
        if (app)
            app->OnUpdateChecked(reinterpret_cast<UpdateResult*>(lParam));
        else
            delete reinterpret_cast<UpdateResult*>(lParam);
        return 0;

    case dk::WM_APP_UPDATE_DOWNLOADED:
        if (app)
            app->OnUpdateDownloaded(reinterpret_cast<DownloadResult*>(lParam));
        else
            delete reinterpret_cast<DownloadResult*>(lParam);
        return 0;

    case dk::WM_APP_FOLDER_CHANGED:
        // Debounce: wait for the change burst to settle, then refresh once.
        SetTimer(hwnd, kFolderRefreshTimer, 200, nullptr);
        return 0;

    case WM_TIMER:
        if (wParam == kFolderRefreshTimer)
        {
            KillTimer(hwnd, kFolderRefreshTimer);
            if (app)
                app->RefreshFolder();
        }
        return 0;

    case dk::WM_TRAY:
        if (LOWORD(lParam) == WM_LBUTTONDBLCLK)
        {
            if (app)
                app->ShowSettings();
            return 0;
        }
        if (LOWORD(lParam) == WM_RBUTTONUP || LOWORD(lParam) == WM_CONTEXTMENU)
        {
            POINT pt{};
            GetCursorPos(&pt);
            HMENU menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, IDM_SETTINGS, L"Settings");
            AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
            AppendMenuW(menu, MF_STRING, IDM_EXIT, L"Close");
            SetForegroundWindow(hwnd);
            const int cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0,
                                           hwnd, nullptr);
            DestroyMenu(menu);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            if (cmd == IDM_SETTINGS && app)
                app->ShowSettings();
            else if (cmd == IDM_EXIT && app)
            {
                app->RemoveTray();
                PostQuitMessage(0);
            }
        }
        return 0;

    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(hwnd, msg, wParam, lParam);
}

// Resolves the folder to display: the saved one, or the Desktop as a fallback.
std::wstring ResolveStartupFolder(const std::wstring& saved)
{
    if (!saved.empty() && GetFileAttributesW(saved.c_str()) != INVALID_FILE_ATTRIBUTES)
        return saved;

    std::wstring folder;
    PWSTR        desktop = nullptr;
    if (SUCCEEDED(SHGetKnownFolderPath(FOLDERID_Desktop, 0, nullptr, &desktop)))
    {
        folder = desktop;
        CoTaskMemFree(desktop);
    }
    return folder;
}
} // namespace

int WINAPI wWinMain(HINSTANCE hInst, HINSTANCE, PWSTR lpCmdLine, int)
{
    // A relaunch right after a self-update is started with "--updated". If an
    // instance somehow already runs (the installer and our relauncher can both
    // fire), such a launch just exits quietly instead of popping up settings.
    const bool afterUpdate = lpCmdLine && wcsstr(lpCmdLine, L"--updated") != nullptr;
    const bool fxmpMode = lpCmdLine && wcsstr(lpCmdLine, L"--fxmp-mode") != nullptr;
#ifdef FXMP_DOCK_INPROCESS_BRIDGE
    const bool inProcess = fxmpMode && wcsstr(lpCmdLine, L"--fxmp-inprocess") != nullptr;
#else
    const bool inProcess = false;
#endif
    const bool fxmpToggle = lpCmdLine && wcsstr(lpCmdLine, L"--fxmp-toggle") != nullptr;
    const bool fxmpHide = lpCmdLine && wcsstr(lpCmdLine, L"--fxmp-hide") != nullptr;
    const bool fxmpSettings = lpCmdLine && wcsstr(lpCmdLine, L"--fxmp-settings") != nullptr;
    const bool fxmpExit = lpCmdLine && wcsstr(lpCmdLine, L"--fxmp-exit") != nullptr;
    std::wstring monitorId;
    if (lpCmdLine)
    {
        constexpr wchar_t kMonitorArg[] = L"--fxmp-monitor=";
        if (const wchar_t* start = wcsstr(lpCmdLine, kMonitorArg))
        {
            const wchar_t* value = start + wcslen(kMonitorArg);
            const wchar_t* end = wcschr(value, L' ');
            monitorId.assign(value, end ? static_cast<size_t>(end - value) : wcslen(value));
        }
    }

    // Single-instance guard: a normal second launch asks the running one to open
    // its settings, then exits.
    const wchar_t* ctrlClass = fxmpMode ? L"FxmpDockCtrl" : L"DockCtrl";
    const wchar_t* mutexName = fxmpMode ? L"Local\\fxmp_dock_singleton_4F1C"
                                        : L"Local\\dock_singleton_4F1C";

    // Shutdown helpers may race the integrated instance while it is still
    // initializing. Open the existing mutex (never create/own it here), then
    // wait for either its control window or the owner's exit before succeeding.
    if (fxmpMode && fxmpExit)
    {
        const ULONGLONG deadline = GetTickCount64() + 30000;
        while (GetTickCount64() < deadline)
        {
            HANDLE running = OpenMutexW(SYNCHRONIZE | MUTEX_MODIFY_STATE, FALSE, mutexName);
            if (!running)
            {
                Sleep(25);
                continue;
            }

            if (HWND existing = FindWindowW(ctrlClass, nullptr))
            {
                DWORD_PTR ignored = 0;
                SendMessageTimeoutW(existing, WM_CLOSE, 0, 0,
                                    SMTO_ABORTIFHUNG | SMTO_BLOCK, 2000, &ignored);
                const DWORD wait = WaitForSingleObject(running, 5000);
                if (wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED)
                {
                    ReleaseMutex(running);
                    CloseHandle(running);
                    return 0;
                }
                CloseHandle(running);
                return 2;
            }

            const DWORD wait = WaitForSingleObject(running, 25);
            if (wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED)
            {
                ReleaseMutex(running);
                CloseHandle(running);
                return 0;
            }
            CloseHandle(running);
        }
        return 2;
    }

    HANDLE singleton = CreateMutexW(nullptr, TRUE, mutexName);
    const DWORD singletonError = GetLastError();
    struct CloseSingleton {
        HANDLE handle;
        ~CloseSingleton() { if (handle) CloseHandle(handle); }
    } singletonGuard{singleton};
    if (inProcess && (!singleton || singletonError == ERROR_ALREADY_EXISTS))
        return 1; // Never send commands to a legacy or foreign Dock.
    if (singleton && singletonError == ERROR_ALREADY_EXISTS)
    {
        if (!afterUpdate)
            if (HWND existing = FindWindowW(ctrlClass, nullptr))
            {
                if (fxmpMode)
                {
                    COPYDATASTRUCT data{ dk::WM_FXMP_SET_MONITOR,
                                         static_cast<DWORD>((monitorId.size() + 1) * sizeof(wchar_t)),
                                         monitorId.empty() ? nullptr
                                                           : const_cast<wchar_t*>(monitorId.c_str()) };
                    if (!monitorId.empty())
                        SendMessageW(existing, WM_COPYDATA, 0, reinterpret_cast<LPARAM>(&data));
                    const UINT command = fxmpExit ? WM_CLOSE
                                        : fxmpSettings ? dk::WM_APP_SHOWSETTINGS
                                        : fxmpHide ? dk::WM_APP_HIDE
                                        : fxmpToggle ? dk::WM_APP_TOGGLE : dk::WM_APP_SHOW;
                    if (fxmpExit)
                    {
                        SendMessageW(existing, WM_CLOSE, 0, 0);
                        if (singleton)
                        {
                            const DWORD wait = WaitForSingleObject(singleton, 5000);
                            if (wait == WAIT_ABANDONED || wait == WAIT_OBJECT_0)
                                ReleaseMutex(singleton);
                            else
                            {
                                return 2;
                            }
                        }
                    }
                    else
                        PostMessageW(existing, command, 0, 0);
                }
                else
                    PostMessageW(existing, dk::WM_APP_SHOWSETTINGS, 0, 0);
            }
        return 0;
    }

    // Hide/exit are control messages only. They must never start a fresh dock
    // process if the native overlay is not already running.
    if (fxmpMode && (fxmpHide || fxmpExit))
    {
        return 0;
    }

#ifdef FXMP_DOCK_INPROCESS_BRIDGE
    if (inProcess && dock_bridge_should_stop())
        return 0;
#endif

    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

    if (FAILED(CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED)))
        return 1;

    INITCOMMONCONTROLSEX icc{ sizeof(icc), ICC_STANDARD_CLASSES | ICC_BAR_CLASSES };
    InitCommonControlsEx(&icc);

    ComPtr<IWICImagingFactory> wic;
    if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
                                IID_PPV_ARGS(&wic))))
    {
        CoUninitialize();
        return 1;
    }

    Settings   settings    = LoadSettings();
    const bool firstLaunch = !SettingsExist();
    if (firstLaunch && !fxmpMode)
        SaveSettings(settings); // create the store now so we greet only once
    settings.folder = ResolveStartupFolder(settings.folder);

    FolderModel model;
    model.SetFolder(settings.folder);
    model.Refresh();

    OverlayWindow overlay;
    if (!overlay.Initialize(hInst, &model, wic.Get()))
    {
        CoUninitialize();
        return 1;
    }
    overlay.SetMonitorId(monitorId);

    WNDCLASSEXW wc{ sizeof(wc) };
    wc.lpfnWndProc   = CtrlProc;
    wc.hInstance     = hInst;
    wc.lpszClassName = ctrlClass;
    RegisterClassExW(&wc);

    KeyboardHook hook;

    App app;
    app.hInst    = hInst;
    app.wic      = wic.Get();
    app.model    = &model;
    app.overlay  = &overlay;
    app.hook     = &hook;
    app.settings = settings;
    app.integratedMode = fxmpMode;

    HWND ctrl = CreateWindowExW(WS_EX_TOOLWINDOW, ctrlClass, L"dock", WS_POPUP, 0, 0, 0,
                                0, nullptr, nullptr, hInst, nullptr);
    if (!ctrl)
    {
        overlay.Shutdown();
        CoUninitialize();
        return 1;
    }
    app.ctrl = ctrl;
    SetWindowLongPtrW(ctrl, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(&app));

    if (!fxmpMode)
        app.AddTray();

    hook.SetCallbacks([ctrl] { PostMessageW(ctrl, dk::WM_APP_SHOW, 0, 0); },
                      [ctrl] { PostMessageW(ctrl, dk::WM_APP_HIDE, 0, 0); },
                      [ctrl] { PostMessageW(ctrl, dk::WM_APP_TOGGLE, 0, 0); });
    if (!fxmpMode)
        hook.Install();
    app.ApplyAll(); // pushes settings to overlay + hook + tray

    // Kick off the (non-blocking) icon load now that the control window exists.
    model.StartIconLoad(ctrl, dk::WM_APP_ICONS_READY, 128);

    // Watch the folder so the overlay reflects files added/removed/renamed.
    app.StartWatching();

    // On the very first launch, open settings so the user can pick a folder;
    // the Desktop is shown as a live preview behind it in the meantime.
    if (firstLaunch && !fxmpMode)
        PostMessageW(ctrl, dk::WM_APP_SHOWSETTINGS, 0, 0);
    else if (!fxmpMode && app.settings.checkForUpdates)
        app.CheckForUpdates(false); // silent unless a newer release is available

    if (fxmpMode && fxmpSettings)
        PostMessageW(ctrl, dk::WM_APP_SHOWSETTINGS, 0, 0);
    else if (fxmpMode && fxmpToggle)
        PostMessageW(ctrl, dk::WM_APP_TOGGLE, 0, 0);

    MSG msg;
#ifdef FXMP_DOCK_INPROCESS_BRIDGE
    if (inProcess && dock_bridge_should_stop())
        PostMessageW(ctrl, WM_CLOSE, 0, 0);
#endif
    while (GetMessageW(&msg, nullptr, 0, 0) > 0)
    {
        // Route dialog-style keyboard navigation (Tab, arrows, Esc, default
        // button, mnemonics) to the settings window while it is open.
        const HWND settingsHwnd = app.SettingsHwnd();
        if (settingsHwnd && IsDialogMessageW(settingsHwnd, &msg))
            continue;
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    app.DestroySettings();
    hook.Uninstall();
    if (!fxmpMode)
        app.RemoveTray();
    overlay.Shutdown();
    CoUninitialize();
    return 0;
}
