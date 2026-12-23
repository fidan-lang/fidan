//! Host-native runtime layout and system link dependencies shared by AOT backends.

use std::path::{Path, PathBuf};

/// Apply the native compiler's executable naming without duplicating an explicit suffix.
pub fn executable_path(path: &Path) -> PathBuf {
    if cfg!(windows)
        && !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        path.with_extension("exe")
    } else {
        path.to_path_buf()
    }
}

pub const WINDOWS_RUNTIME_SYSTEM_LIBS: &[&str] = &[
    "kernel32.lib",
    "ucrt.lib",
    "msvcrt.lib",
    "vcruntime.lib",
    "ws2_32.lib",
    "userenv.lib",
    "ntdll.lib",
    "bcrypt.lib",
    "advapi32.lib",
    "synchronization.lib",
];

/// Prefer colocated release artifacts; recognize only Cargo's known executable layouts.
pub fn runtime_directory(executable: &Path, link_dynamic: bool) -> PathBuf {
    let directory = executable.parent().unwrap_or_else(|| Path::new("."));
    let names: &[&str] = if link_dynamic {
        if cfg!(windows) {
            &["fidan_runtime.dll.lib", "libfidan_runtime.dll.lib"]
        } else if cfg!(target_os = "macos") {
            &["libfidan_runtime.dylib"]
        } else {
            &["libfidan_runtime.so"]
        }
    } else if cfg!(windows) {
        &["fidan_runtime.lib", "libfidan_runtime.lib"]
    } else {
        &["libfidan_runtime.a"]
    };
    let has_runtime = |directory: &Path| names.iter().any(|name| directory.join(name).is_file());
    if has_runtime(directory) {
        return directory.to_path_buf();
    }
    let dependencies = directory.join("deps");
    if has_runtime(&dependencies) {
        return dependencies;
    }
    let profile = if directory.file_name().is_some_and(|name| name == "deps") {
        directory.parent()
    } else if directory.file_name().is_some_and(|name| name == "out") {
        // Cargo uses build/<crate-hash>/out and build/<crate>/<hash>/out layouts.
        directory
            .parent()
            .and_then(Path::parent)
            .and_then(|candidate| {
                if candidate.file_name().is_some_and(|name| name == "build") {
                    Some(candidate)
                } else {
                    candidate
                        .parent()
                        .filter(|build| build.file_name().is_some_and(|name| name == "build"))
                }
            })
            .and_then(Path::parent)
    } else {
        None
    };
    if let Some(profile) = profile {
        for candidate in [profile.to_path_buf(), profile.join("deps")] {
            if has_runtime(&candidate) {
                return candidate;
            }
        }
    }
    directory.to_path_buf()
}

/// A Windows DLL may be emitted separately from its linker import library.
pub fn windows_runtime_dll(executable: &Path) -> Option<PathBuf> {
    let directory = runtime_directory(executable, true);
    let profile = directory
        .parent()
        .filter(|_| directory.file_name().is_some_and(|name| name == "deps"));
    [
        Some(executable.parent()?.join("fidan_runtime.dll")),
        Some(directory.join("fidan_runtime.dll")),
        Some(directory.join("deps/fidan_runtime.dll")),
        profile.map(|profile| profile.join("fidan_runtime.dll")),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_names_follow_the_native_compiler_contract() {
        #[cfg(windows)]
        let cases = [
            ("out/tool", "out/tool.exe"),
            ("out/tool.exe", "out/tool.exe"),
            ("out/tool.EXE", "out/tool.EXE"),
            ("out/my.tool", "out/my.exe"),
        ];
        #[cfg(not(windows))]
        let cases = [
            ("out/tool", "out/tool"),
            ("out/tool.exe", "out/tool.exe"),
            ("out/tool.EXE", "out/tool.EXE"),
            ("out/my.tool", "out/my.tool"),
        ];
        for (input, expected) in cases {
            assert_eq!(executable_path(Path::new(input)), Path::new(expected));
        }
    }

    #[test]
    fn runtime_lookup_supports_cargo_layouts_without_searching_unrelated_ancestors() {
        let root = std::env::temp_dir().join(format!(
            "fidan-native-layout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = root.join("custom-target-triple/custom-profile");
        std::fs::create_dir_all(profile.join("build/test-hash/out")).unwrap();
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        std::fs::write(
            profile.join(if cfg!(windows) {
                "fidan_runtime.lib"
            } else {
                "libfidan_runtime.a"
            }),
            b"profile",
        )
        .unwrap();
        std::fs::write(
            profile.join("deps/fidan_runtime.dll"),
            b"partial dependency outputs",
        )
        .unwrap();
        for binary in [
            "fidan",
            "deps/test-binary",
            "build/test-hash/out/test-binary",
            "build/fidan-driver/test-hash/out/test-binary",
        ] {
            assert_eq!(runtime_directory(&profile.join(binary), false), profile);
        }
        let installed = profile.join("installed");
        assert_eq!(
            runtime_directory(&installed.join("fidan"), false),
            installed
        );
        let out = profile.join("build/test-hash/out");
        std::fs::write(
            out.join(if cfg!(windows) {
                "fidan_runtime.lib"
            } else {
                "libfidan_runtime.a"
            }),
            b"colocated",
        )
        .unwrap();
        assert_eq!(runtime_directory(&out.join("test-binary"), false), out);
        std::fs::remove_file(profile.join(if cfg!(windows) {
            "fidan_runtime.lib"
        } else {
            "libfidan_runtime.a"
        }))
        .unwrap();
        std::fs::write(
            profile.join(if cfg!(windows) {
                "deps/fidan_runtime.lib"
            } else {
                "deps/libfidan_runtime.a"
            }),
            b"deps",
        )
        .unwrap();
        assert_eq!(
            runtime_directory(&profile.join("fidan"), false),
            profile.join("deps")
        );
        assert_eq!(
            runtime_directory(&profile.join("build/other-hash/out/test-binary"), false),
            profile.join("deps")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn static_and_dynamic_runtime_locations_are_independent() {
        let root = std::env::temp_dir().join(format!(
            "fidan-link-modes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let deps = root.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let archive = if cfg!(windows) {
            "fidan_runtime.lib"
        } else {
            "libfidan_runtime.a"
        };
        let shared = if cfg!(windows) {
            "fidan_runtime.dll.lib"
        } else if cfg!(target_os = "macos") {
            "libfidan_runtime.dylib"
        } else {
            "libfidan_runtime.so"
        };
        std::fs::write(root.join(archive), b"static").unwrap();
        std::fs::write(deps.join(shared), b"shared").unwrap();
        let executable = deps.join("test-binary");
        assert_eq!(runtime_directory(&executable, false), root);
        assert_eq!(runtime_directory(&executable, true), deps);
        #[cfg(windows)]
        {
            std::fs::remove_file(deps.join(shared)).unwrap();
            std::fs::write(root.join(shared), b"import library").unwrap();
            std::fs::write(deps.join("fidan_runtime.dll"), b"dll").unwrap();
            assert_eq!(runtime_directory(&executable, true), root);
            assert_eq!(
                windows_runtime_dll(&executable),
                Some(deps.join("fidan_runtime.dll"))
            );
            std::fs::remove_file(deps.join("fidan_runtime.dll")).unwrap();
            std::fs::write(root.join("fidan_runtime.dll"), b"profile dll").unwrap();
            std::fs::rename(root.join(shared), deps.join(shared)).unwrap();
            assert_eq!(runtime_directory(&executable, true), deps);
            assert_eq!(
                windows_runtime_dll(&executable),
                Some(root.join("fidan_runtime.dll"))
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_runtime_links_address_wait_import_library_once() {
        assert_eq!(
            WINDOWS_RUNTIME_SYSTEM_LIBS
                .iter()
                .filter(|name| **name == "synchronization.lib")
                .count(),
            1
        );
    }
}
