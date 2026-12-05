//! Host-native runtime layout and system link dependencies shared by AOT backends.

use std::path::{Path, PathBuf};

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
pub fn runtime_directory(executable: &Path) -> PathBuf {
    let directory = executable.parent().unwrap_or_else(|| Path::new("."));
    let has_runtime = |directory: &Path| {
        [
            "fidan_runtime.lib",
            "libfidan_runtime.lib",
            "libfidan_runtime.a",
            "fidan_runtime.dll",
            "fidan_runtime.dll.lib",
            "libfidan_runtime.so",
            "libfidan_runtime.dylib",
        ]
        .iter()
        .any(|name| directory.join(name).is_file())
    };
    // A dependency directory can hold only the DLL while its static library is in the profile.
    let has_static_runtime = [
        "fidan_runtime.lib",
        "libfidan_runtime.lib",
        "libfidan_runtime.a",
    ]
    .iter()
    .any(|name| directory.join(name).is_file());
    if has_static_runtime {
        return directory.to_path_buf();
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
    profile
        .filter(|profile| has_runtime(profile) || has_runtime(&profile.join("deps")))
        .unwrap_or(directory)
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        std::fs::write(profile.join("libfidan_runtime.a"), b"profile").unwrap();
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
            assert_eq!(runtime_directory(&profile.join(binary)), profile);
        }
        let installed = profile.join("installed");
        assert_eq!(runtime_directory(&installed.join("fidan")), installed);
        let out = profile.join("build/test-hash/out");
        std::fs::write(out.join("fidan_runtime.lib"), b"colocated").unwrap();
        assert_eq!(runtime_directory(&out.join("test-binary")), out);
        std::fs::remove_file(profile.join("libfidan_runtime.a")).unwrap();
        std::fs::write(profile.join("deps/libfidan_runtime.a"), b"deps").unwrap();
        assert_eq!(runtime_directory(&profile.join("fidan")), profile);
        assert_eq!(
            runtime_directory(&profile.join("build/other-hash/out/test-binary")),
            profile
        );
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
