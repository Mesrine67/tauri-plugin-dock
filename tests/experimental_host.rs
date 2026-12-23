// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(all(windows, feature = "rust-native-d2d"))]

use serde::Deserialize;
use tauri::{
    ipc::{CallbackFn, InvokeBody},
    test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY},
    utils::acl::ExecutionContext,
    webview::InvokeRequest,
    Manager, WebviewWindowBuilder,
};
use tauri_plugin_dock::api::experimental::HostDock;

#[derive(Debug, Deserialize)]
struct Status {
    visible: bool,
    supported: bool,
}

#[test]
fn explicit_plugin_instance_routes_existing_ipc_without_starting_legacy_renderer() {
    // Separate test executable: the legacy terminal gate is process-wide.
    let mut context = mock_context(noop_assets());
    for name in ["get_status", "hide", "open_settings"] {
        context
            .runtime_authority_mut()
            .__allow_command(format!("plugin:dock|{name}"), ExecutionContext::Local);
    }
    #[cfg(not(feature = "rust-only"))]
    let plugin = tauri_plugin_dock::init_experimental();
    #[cfg(feature = "rust-only")]
    let plugin = tauri_plugin_dock::init();
    let app = mock_builder().plugin(plugin).build(context).unwrap();
    let state = app.state::<HostDock>();
    assert!(!state.visible().unwrap());
    #[cfg(not(feature = "rust-only"))]
    assert!(
        tauri_plugin_dock::api::show().is_err(),
        "legacy C++ was not terminally gated"
    );

    #[cfg(feature = "rust-only")]
    assert!(!tauri_plugin_dock::api::managed(app.handle())
        .unwrap()
        .visible()
        .unwrap());

    let webview = WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let invoke = |command: &str| {
        get_ipc_response(
            &webview,
            InvokeRequest {
                cmd: format!("plugin:dock|{command}"),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: "http://tauri.localhost".parse().unwrap(),
                body: InvokeBody::default(),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
    };
    let status: Status = invoke("get_status").unwrap().deserialize().unwrap();
    assert!(status.supported && !status.visible);
    assert!(invoke("hide").is_ok());
    let unsupported = invoke("open_settings").unwrap_err().to_string();
    assert!(unsupported.contains("legacy native settings dialog"));
    // No ACL was granted to show or any selection action in this isolated context.
    assert!(invoke("show").is_err());
    assert!(invoke("take_selection").is_err());
}
