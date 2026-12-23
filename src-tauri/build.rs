fn main() {
    #[cfg(feature = "desktop")]
    {
        let manifest = tauri_build::AppManifest::new().commands(&[
            "discover",
            "open_session",
            "session_connected",
            "set_keyboard",
            "cancel_download",
        ]);
        tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
            .expect("build Tauri resources");
    }
}
