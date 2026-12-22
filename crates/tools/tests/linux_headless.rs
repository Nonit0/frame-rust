#![cfg(target_os = "linux")]

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use frame_pkg::{TexFile, build_synthetic_pkg, build_synthetic_tex_v3};
use frame_render::compare_png_files;

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let dir = std::env::temp_dir().join(format!(
                "frame-rust-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create fixture directory: {err}"),
            }
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_frame-tools"))
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env_remove("STEAM_PATH")
            .env_remove("FRAME_WE_ASSETS")
            .env_remove("FRAME_DISABLE_SHADER_CACHE")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .output()
            .unwrap()
    }

    fn success(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn failure(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!error.contains("Worker panic"), "{error}");
        error
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn linux_headless_cli_smoke() {
    let dir = FixtureDir::new();
    let root = &dir.0;
    let texture = build_synthetic_tex_v3(0, 0, 4, 4, 4, 4, -1, false, &[0, 200, 0, 255].repeat(16));
    let scene = br#"{
        "general":{"orthogonalprojection":{"width":64,"height":64},"clearcolor":"0 0 0"},
        "objects":[{"id":1,"name":"BG","image":"models/bg.json","origin":"32 32 0","size":"64 64","scale":"1 1 1","alpha":1.0}]
    }"#;
    let pkg = build_synthetic_pkg(
        "PKGV0002",
        &[
            ("scene.json", scene),
            ("models/bg.json", br#"{"material":"materials/bg.json"}"#),
            (
                "materials/bg.json",
                br#"{"passes":[{"shader":"fallback_test","textures":["bg"]}]}"#,
            ),
            ("materials/bg.tex", &texture),
        ],
    );
    fs::write(root.join("scene.pkg"), pkg).unwrap();
    dir.success(&["pkg-extract", "scene.pkg", "extracted"]);
    assert_eq!(fs::read(root.join("extracted/scene.json")).unwrap(), scene);
    dir.success(&["tex-to-png", "scene.pkg", "pngs"]);
    assert!(root.join("pngs/materials/bg.png").is_file());
    assert!(dir.success(&["scene-dump", "scene.pkg"]).contains("BG"));

    let rendered = dir.success(&[
        "render-scene",
        "scene.pkg",
        "--out",
        "scene.png",
        "--size",
        "64x64",
    ]);
    assert!(rendered.contains("Vulkan"), "{rendered}");
    assert!(rendered.contains("GPU type"), "{rendered}");
    assert!(rendered.contains("rendered=1, skipped=0"), "{rendered}");

    // Reference pixels are known independently of the GPU render: an opaque green frame.
    let expected_tex = build_synthetic_tex_v3(
        0,
        0,
        64,
        64,
        64,
        64,
        -1,
        false,
        &[0, 200, 0, 255].repeat(64 * 64),
    );
    TexFile::from_bytes(&expected_tex)
        .unwrap()
        .write_png(0, &root.join("expected.png"))
        .unwrap();
    let report = compare_png_files(&root.join("expected.png"), &root.join("scene.png"), None)
        .expect("decode and compare generated image");
    assert_eq!((report.width, report.height), (64, 64));
    assert!(report.p99_channel_error <= 3, "{report:?}");
    assert!(report.mae <= 1.0, "{report:?}");
    let compared = dir.success(&[
        "compare",
        "expected.png",
        "scene.png",
        "--min-ssim",
        "0.9999",
    ]);
    assert!(compared.contains("64x64"), "{compared}");

    // MP4 scene textures must fail explicitly rather than render as a static image.
    let fake_mp4 = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom";
    let video_tex = build_synthetic_tex_v3(0, 0, 2, 2, 2, 2, -1, false, fake_mp4);
    fs::write(root.join("extracted/materials/bg.tex"), video_tex).unwrap();
    let error = dir.failure(&[
        "render-scene",
        "extracted",
        "--out",
        "video.png",
        "--size",
        "64x64",
    ]);
    assert!(
        error.contains("embedded MP4 video textures are unsupported"),
        "{error}"
    );
    assert!(!root.join("video.png").exists());
}

#[test]
fn linux_headless_discovery_and_shader_cache() {
    let dir = FixtureDir::new();
    let root = &dir.0;
    // Discover a native Steam root through XDG_DATA_HOME and audit a synthetic shader.
    let steam = root.join("data/Steam");
    let assets = steam.join("steamapps/common/wallpaper_engine/assets");
    fs::create_dir_all(assets.join("shaders")).unwrap();
    fs::write(
        assets.join("shaders/test.frag"),
        "void main() { gl_FragColor = vec4(1.0); }",
    )
    .unwrap();
    let audit = dir.success(&["shader-audit"]);
    assert!(audit.contains("Passed     : 1"), "{audit}");
    assert!(root.join("cache/frame-rust/shader-cache").is_dir());

    let workshop = steam.join("steamapps/workshop/content/431960/123");
    let local = root.join("data/frame-rust/catalog/local");
    for (project, title) in [(&workshop, "Steam fixture"), (&local, "Local fixture")] {
        fs::create_dir_all(project).unwrap();
        fs::write(
            project.join("project.json"),
            format!(r#"{{"title":"{title}","type":"scene","file":"scene.json"}}"#),
        )
        .unwrap();
        fs::write(project.join("scene.json"), br#"{"objects":[]}"#).unwrap();
    }
    let library = dir.success(&["list-library"]);
    assert!(library.contains("Steam fixture"), "{library}");
    assert!(library.contains("Local fixture"), "{library}");
    let settings = dir.success(&["show-config"]);
    assert!(
        settings.contains(
            &root
                .join("config/frame-rust/settings.json")
                .display()
                .to_string()
        )
    );
}

#[test]
fn linux_headless_reports_unsupported_and_invalid_commands() {
    let dir = FixtureDir::new();
    let root = &dir.0;
    let help = dir.run(&["--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stderr).unwrap();
    for command in [
        "render-scene",
        "render-live2d",
        "pkg-extract",
        "tex-to-png",
        "scene-dump",
        "shader-audit",
        "compare",
        "list-library",
        "show-config",
    ] {
        assert!(help.contains(command), "{command} absent from help");
    }
    let unsupported_help = help.split_once("Unsupported commands:").unwrap().1;
    for unsupported in [
        "probe-desktop",
        "test-gdi-embed",
        "bench-wgpu-24h2",
        "bench-video",
        "run-web",
        "test-web-shim",
        "probe-audio",
        "run-app",
    ] {
        assert!(unsupported_help.contains(unsupported));
        let error = dir.failure(&[unsupported]);
        assert!(error.contains("unsupported on this platform"), "{error}");
    }

    assert!(
        dir.failure(&["not-a-command"])
            .contains("Unknown subcommand")
    );

    // No redistributable Live2D model fixture is bundled. Check the CLI's error path.
    let error = dir.failure(&[
        "render-live2d",
        "missing.model3.json",
        "--out",
        "live2d.png",
    ]);
    assert!(error.contains("No `.model3.json`"), "{error}");
    assert!(!root.join("live2d.png").exists());
}

#[test]
fn linux_headless_rejects_archive_paths_outside_output_directory() {
    let dir = FixtureDir::new();
    let texture = build_synthetic_tex_v3(0, 0, 1, 1, 1, 1, -1, false, &[0, 0, 0, 255]);
    for path in ["../escaped.tex", "C:/escaped.tex", "/escaped.tex"] {
        let pkg = build_synthetic_pkg("PKGV0002", &[(path, &texture)]);
        fs::write(dir.0.join("unsafe.pkg"), pkg).unwrap();
        for cmd in ["pkg-extract", "tex-to-png"] {
            let error = dir.failure(&[cmd, "unsafe.pkg", "out"]);
            assert!(
                error.contains("Unsafe archive entry path rejected"),
                "{error}"
            );
        }
        assert!(!dir.0.join("escaped.tex").exists());
        assert!(!dir.0.join("escaped.png").exists());
    }
}
