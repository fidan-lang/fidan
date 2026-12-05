#![allow(unused_crate_dependencies)]

use fidan_driver::install::{installed_llvm_toolchains, resolve_fidan_home};
use fidan_driver::{
    Backend, CompileOptions, EmitKind, ExecutionMode, FrontendOutput, LtoMode, OptLevel, Session,
    StripMode, compile, compile_file_to_mir,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before unix epoch")
        .as_nanos();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{prefix}_{}_{}",
        std::process::id(),
        nonce
    ));
    fs::create_dir_all(&path).expect("create temp dir");
    path
}

fn remove_native_fixtures(path: &Path) {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    if let Err(error) = fs::remove_dir_all(path) {
        // Windows can retain an executed image after the child has exited.
        // Keep that evidence under Cargo's target/tmp, without hiding real IO errors.
        if cfg!(windows) && error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            eprintln!(
                "Windows still holds a test image; retained {}: {error}",
                path.display()
            );
        } else {
            panic!("remove native fixtures {}: {error}", path.display());
        }
    }
}

fn concurrent_source() -> &'static str {
    r#"var counter = 0

action bump_many with (times oftype integer) {
    var i = 0
    while i < times {
        counter = counter + 1
        i = i + 1
    }
}

action main {
    concurrent {
        task A { bump_many(100000) }
        task B { bump_many(100000) }
    }
    assert_eq(counter, 200000)
    print(counter)
}

main()
"#
}

fn spawn_source() -> &'static str {
    r#"var counter = Shared(0)

action bump returns integer {
    counter.set(counter.get() + 1)
    return counter.get()
}

action main {
    var pendingStatic = spawn bump()
    assert_eq(counter.get(), 0)
    assert_eq(await pendingStatic, 1)
    assert_eq(counter.get(), 1)

    var work = action with () returns integer {
        counter.set(counter.get() + 1)
        return counter.get()
    }
    var pendingDynamic = spawn work()
    assert_eq(counter.get(), 1)
    assert_eq(await pendingDynamic, 2)
    assert_eq(counter.get(), 2)
    print(counter.get())
}

main()
"#
}

fn scheduler_source() -> &'static str {
    r#"var trace = Shared(0)

action inner returns integer {
    trace.set(trace.get() * 10 + 3)
    return trace.get()
}

action main {
    concurrent {
        task A {
            trace.set(trace.get() * 10 + 1)
            var pending = spawn inner()
            assert_eq(await pending, 123)
            trace.set(trace.get() * 10 + 4)
        }
        task B {
            trace.set(trace.get() * 10 + 2)
        }
    }
    assert_eq(trace.get(), 1234)
    print(trace.get())
}

main()
"#
}

fn weak_shared_source() -> &'static str {
    r#"action main {
    var shared = Shared(12)
    var weak = WeakShared(shared)
    assert_eq(type(weak), "WeakShared")
    assert_eq(weak.isAlive(), true)

    var revived = weak.upgrade()
    assert_eq(type(revived), "Shared")
    assert_eq(revived.get(), 12)

    revived = nothing
    shared = nothing
    assert_eq(weak.isAlive(), false)
    assert_eq(weak.upgrade(), nothing)
    print("weak-ok")
}

main()
"#
}

fn object_method_source() -> &'static str {
    r#"use std.math.{sqrt}

object Point {
    var x oftype float = 0.0
    var y oftype float = 0.0

    new with (certain x oftype float, certain y oftype float) {
        this.x = x
        this.y = y
    }

    action distance_to with (certain other oftype Point) returns float {
        var dx = this.x - other.x
        var dy = this.y - other.y
        return sqrt(dx * dx + dy * dy)
    }
}

action main {
    var p1 = Point(0.0, 0.0)
    var p2 = Point(3.0, 4.0)
    assert_eq(p1.distance_to(p2), 5.0)
    print(p1.distance_to(p2))
}

main()
"#
}

fn stdlib_function_value_source() -> &'static str {
    r#"use std.string as strings

action apply_to_string with (value, fn) returns string {
    return fn(value)
}

action apply_substr with (value, start, finish, fn) returns string {
    return fn(value, start, finish)
}

action main {
    var to_text = string
    assert_eq(apply_to_string(42, to_text), "42")

    var substr_fn = strings.substr
    assert_eq(apply_substr("abcdef", 2, 5, substr_fn), "cde")
    print("ok")
}

main()
"#
}

fn builtin_assert_source() -> &'static str {
    r#"assert_eq(20 + 22, 42)
assert_ne(20 + 21, 42)
print("ok")
"#
}

fn parallel_reduce_source() -> &'static str {
    r#"use std.parallel.{parallelReduce}

action reduce_sum with (certain acc oftype integer, certain item oftype integer) returns integer {
    return acc + item
}

action main {
    assert_eq(parallelReduce([1, 2, 3, 4], 0, reduce_sum), 10)
    print("10")
}

main()
"#
}

fn parallel_reduce_top_level_source() -> &'static str {
    r#"use std.parallel.{parallelReduce}

action reduce_sum with (certain acc oftype integer, certain item oftype integer) returns integer {
    return acc + item
}

var reduced_parallel = parallelReduce([1, 2, 3, 4], 0, reduce_sum)
assert_eq(reduced_parallel, 10)
print("10")
"#
}

fn scalar_conversion_source() -> &'static str {
    r#"assert(boolean(1) == true)
assert(string(99) == "99")
assert(integer("42") == 42)
assert(float("3.5") == 3.5)
print("ok")
"#
}

fn time_format_source() -> &'static str {
    r#"use std.time

var fixed = 1700000000000
assert_eq(time.date(fixed), "2023-11-14")
assert_eq(time.time(fixed), "22:13:20")
assert_eq(time.datetime(fixed), "2023-11-14 22:13:20")
assert_eq(len(time.time(fixed)), 8)
assert_eq(len(time.datetime(fixed)), 19)
print("ok")
"#
}

fn default_args_source() -> &'static str {
    r#"action approx_equal with (
    certain a oftype float,
    certain b oftype float,
    optional rel_tol oftype float = 0.0000001,
    optional abs_tol oftype float = 0.0001
) returns boolean {
    var diff = a - b
    if diff < 0.0 {
        diff = 0.0 - diff
    }
    return diff <= abs_tol or diff <= rel_tol
}

assert(approx_equal(4.0, 4.0))
assert_eq(approx_equal(4.0, 4.2), false)
print("ok")
"#
}

fn percent_assign_source() -> &'static str {
    r#"action fold_mod with (certain value oftype integer, certain divisor oftype integer) returns integer {
    var local = value
    local %= divisor
    return local
}

action main {
    var total = 20
    total %= 6
    assert_eq(total, 2)

    assert_eq(fold_mod(20, 7), 6)
    assert_eq(fold_mod(15, 4), 3)
    assert_eq(fold_mod(9, 5), 4)
    print("ok")
}

main()
"#
}

fn collections_helpers_source() -> &'static str {
    r#"use std.collections

var enumerated = collections.enumerate(["a", "b", "c"])
assert_eq(enumerated[0][0], 0)
assert_eq(enumerated[0][1], "a")
assert_eq(enumerated[2][0], 2)

var zipped = collections.zip([1, 2], ["a", "b"])
assert_eq("{zipped[0]}", "(1, a)")
assert_eq(zipped[1][1], "b")

var chunked = collections.chunk([1, 2, 3, 4, 5], 2)
assert_eq(len(chunked), 3)
assert_eq(chunked[1][0], 3)
assert_eq(chunked[2][0], 5)

var windows = collections.window([1, 2, 3, 4], 3)
assert_eq(len(windows), 2)
assert_eq(windows[1][2], 4)

var partitioned = collections.partition([0, 1, nothing, "ok", false])
assert_eq("{partitioned}", "([1, ok], [0, nothing, false])")
assert_eq(len(partitioned[0]), 2)
assert_eq(len(partitioned[1]), 3)

var grouped = collections.groupBy(["red", "blue", "red"])
assert_eq(len(grouped["red"]), 2)
assert_eq(len(grouped["blue"]), 1)
print("ok")
"#
}

fn hashset_source() -> &'static str {
    r#"use std.collections

action main {
    var numbers oftype hashset oftype integer set hashset([1, 2, 2, 3])
    assert_eq(type(numbers), "hashset")
    assert_eq(numbers.len(), 3)
    assert_eq(numbers.contains(2), true)

    numbers.insert(5)
    numbers.remove(1)
    assert_eq(numbers.contains(1), false)

    var overlap set hashset([3, 4])
    var merged set numbers.union(overlap)
    var shared set numbers.intersect(overlap)
    var only_numbers set numbers.diff(overlap)

    assert_eq(merged.contains(4), true)
    assert_eq(shared.contains(3), true)
    assert_eq(only_numbers.contains(5), true)
    assert_eq(len(merged.toList()), 4)

    var legacy set hashset(["x", "x", "y"])
    assert_eq(type(legacy), "hashset")
    assert_eq(collections.setContains(legacy, "x"), true)
    assert_eq(collections.setLen(legacy), 2)
    assert_eq(len(collections.setToList(legacy)), 2)

    var tuple_values oftype hashset oftype (integer, string) set hashset([(1, "a"), (1, "a"), (2, "b")])
    assert_eq(tuple_values.len(), 2)
    assert_eq(tuple_values.contains((2, "b")), true)

    var scores oftype dict oftype (string, integer) set {"ada": 42}
    assert_eq(scores.get("ada"), 42)
    assert_eq(scores["ada"], 42)
    scores.set("grace", 99)
    assert_eq(scores.containsKey("grace"), true)
    assert_eq(scores["grace"], 99)
    assert_eq(len(scores.keys()), 2)
    assert_eq(len(scores.values()), 2)
    assert_eq(len(scores.entries()), 2)
    scores.remove("grace")
    assert_eq(scores.containsKey("grace"), false)

    var truthy_scores oftype dict oftype (boolean, integer) set {true: 7, false: 3}
    assert_eq(truthy_scores.get(true), 7)
    truthy_scores[false] = 11
    assert_eq(truthy_scores[false], 11)

    var tuple_scores oftype dict oftype ((string, integer), integer) set {("ada", 1): 42}
    assert_eq(tuple_scores.get(("ada", 1)), 42)
    tuple_scores[("grace", 2)] = 77
    assert_eq(tuple_scores[("grace", 2)], 77)
    print("ok")

}

main()
"#
}

fn invalid_hashset_constructor_source() -> &'static str {
    r#"action main {
    var source oftype dynamic = 42
    var bad = hashset(source)
    print(bad)
}

main()
"#
}

fn json_roundtrip_source(dict_path: &str, set_path: &str) -> String {
    format!(
        r#"use std.json

action main {{
    var tuple_scores = {{(1, true): "ok", (2, false): "nope"}}
    assert_eq(json.dump(tuple_scores, "{dict_path}"), true)
    var loaded_scores = json.load("{dict_path}")
    assert_eq(loaded_scores[(1, true)], "ok")
    assert_eq(loaded_scores[(2, false)], "nope")

    var tuple_values = hashset([(1, "a"), (1, "a"), (2, "b")])
    assert_eq(json.dump(tuple_values, "{set_path}"), true)
    var loaded_values = json.load("{set_path}")
    assert_eq(type(loaded_values), "hashset")
    assert_eq(loaded_values.len(), 2)
    assert_eq(loaded_values.contains((2, "b")), true)
    print("ok")
}}

main()
"#
    )
}

fn tuple_literal_source() -> &'static str {
    r#"var pair = (42, "ok")
assert_eq(type(pair), "tuple")
assert_eq(pair[0], 42)
assert_eq(pair[1], "ok")
print("ok")
"#
}

fn iterable_loop_source() -> &'static str {
    r#"action main {
    var tasks oftype hashset oftype integer set hashset([1, 2, 2, 3])
    var total = 0
    for item in tasks {
        total = total + item
    }
    assert_eq(total, 6)

    var tuple_values = (4, 5, 6)
    var tuple_total = 0
    for value in tuple_values {
        tuple_total = tuple_total + value
    }
    assert_eq(tuple_total, 15)

    var ran_hashset = Shared(false)
    parallel for item in tasks {
        assert_eq(tasks.contains(item), true)
        ran_hashset.set(true)
    }
    assert_eq(ran_hashset.get(), true)

    var ran_tuple = Shared(false)
    parallel for value in tuple_values {
        assert(value >= 4)
        ran_tuple.set(true)
    }
    assert_eq(ran_tuple.get(), true)
    print("ok")
}

main()
"#
}

fn async_std_source() -> &'static str {
    r#"use std.async

action compute returns integer {
    return 41
}

var pending = spawn compute()
var gathered = async.gather([async.ready(1), pending, async.ready(3)])
var results = await gathered
assert_eq(results[0], 1)
assert_eq(results[1], 41)
assert_eq(results[2], 3)

var raced = await async.waitAny([async.sleep(25), async.ready(99)])
assert_eq("{raced}", "(1, 99)")
assert_eq(raced[0], 1)
assert_eq(raced[1], 99)

var timeoutFast = await async.timeout(async.ready(7), 10)
assert_eq("{timeoutFast}", "(true, 7)")
assert_eq(timeoutFast[0], true)
assert_eq(timeoutFast[1], 7)

var timeoutSlow = await async.timeout(async.sleep(20), 1)
assert_eq(timeoutSlow[0], false)
assert_eq(timeoutSlow[1], nothing)

var sleeper = async.sleep(1)
assert_eq(await sleeper, nothing)
print("ok")
"#
}

fn io_runtime_error_catch_source(path: &str) -> String {
    format!(
        r#"use std.io

action main {{
    attempt {{
        var value = io.readFile("{path}")
        print("unexpected: {{value}}")
    }} catch err {{
        assert_eq(type(err), "string")
        assert_eq(err.contains("R3001"), true)
        assert_eq(err.contains("failed to open file"), true)
        print("io-caught")
    }}
}}

main()
"#
    )
}

fn json_runtime_error_unhandled_source(path: &str) -> String {
    format!(
        r#"use std.json

action main {{
    var value = json.load("{path}")
    print("unexpected: {{value}}")
}}

main()
"#
    )
}

fn raw_string_source() -> &'static str {
    r#"assert_eq(r"literal \n {value}", "literal \\n \{value\}")
print("ok")
"#
}

fn multiline_string_source() -> &'static str {
    include_str!("../../../test/examples/multiline_strings.fdn")
}

fn repeated_assert_source() -> &'static str {
    r#"use std.io
use std.time

var root = io.join("LOCAL", "repeat-aot-" + string(time.now()))
var file = io.join(root, "x.txt")
var ok1 = io.makeDir(root)
var ok2 = io.writeFile(file, "a")
var ok3 = io.appendFile(file, "b")

assert(ok1)
assert(ok2)
assert(ok3)
assert_eq(io.readFile(file), "ab")
print("ok")
"#
}

fn branching_input_loop_source() -> &'static str {
    r#"action main {
    while true {
        const var command = input("cmd: ")
        if command == "add" {
            const var description = input("desc: ")
            print(description)
        } otherwise when command == "list" {
            print("list")
        } otherwise when command == "remove" {
            const var description = input("remove: ")
            print(description)
        } otherwise when command == "exit" {
            print("bye")
            break
        } else {
            print("bad")
        }
    }
}

main()
"#
}

fn top_level_scalar_globals_source() -> &'static str {
    r#"var a = 120000000
var b = 60000000
var c = 80000000
var d = 4

assert_eq(a, 120000000)
assert_eq(b, 60000000)
assert_eq(c, 80000000)
assert_eq(d, 4)
print("ok")
"#
}

#[derive(Debug, Clone)]
struct AotTestSettings {
    opt_level: OptLevel,
    mir_transform: Option<fn(&mut fidan_mir::MirProgram)>,
    emit_obj: bool,
    lto: LtoMode,
    strip: StripMode,
    target_cpu: Option<String>,
    link_dynamic: bool,
}

impl Default for AotTestSettings {
    fn default() -> Self {
        Self {
            opt_level: OptLevel::O2,
            mir_transform: None,
            emit_obj: false,
            lto: LtoMode::Off,
            strip: StripMode::Off,
            target_cpu: None,
            link_dynamic: false,
        }
    }
}

fn compile_program(source: &str, backend: Backend, output_path: &Path) {
    compile_program_with_settings(source, backend, output_path, &AotTestSettings::default());
}

#[test]
fn dynamic_runtime_linking_and_staging_across_aot_backends() {
    let mut backends = vec![Backend::Cranelift];
    if llvm_available() {
        backends.push(Backend::Llvm);
    }
    for backend in backends {
        let directory = temp_dir("fidan_dynamic_runtime");
        let binary = directory.join(if cfg!(windows) {
            "dynamic.exe"
        } else {
            "dynamic"
        });
        compile_program_with_settings(
            "print(\"dynamic-runtime-ok\")\n",
            backend,
            &binary,
            &AotTestSettings {
                link_dynamic: true,
                ..Default::default()
            },
        );
        #[cfg(windows)]
        assert!(
            directory.join("fidan_runtime.dll").is_file(),
            "stage the DLL beside the executable"
        );
        run_compiled_binary_clean(&binary, "dynamic-runtime-ok");
        remove_native_fixtures(&directory);
    }
}

fn compile_program_with_settings(
    source: &str,
    backend: Backend,
    output_path: &Path,
    settings: &AotTestSettings,
) {
    let src_path = output_path.with_extension("fdn");
    fs::write(&src_path, source).expect("write concurrent smoke source");
    let FrontendOutput {
        interner, mut mir, ..
    } = compile_file_to_mir(&src_path).expect("compile source to MIR");
    if let Some(transform) = settings.mir_transform {
        transform(&mut mir);
    }
    let opts = CompileOptions {
        input: src_path,
        output: Some(output_path.to_path_buf()),
        mode: ExecutionMode::Build,
        emit: if settings.emit_obj {
            vec![EmitKind::Obj]
        } else {
            vec![]
        },
        trace: fidan_driver::TraceMode::None,
        max_errors: None,
        jit_threshold: 0,
        strict_mode: false,
        replay_inputs: vec![],
        program_args: vec![],
        suppress: vec![],
        sandbox: None,
        opt_level: settings.opt_level,
        extra_lib_dirs: vec![],
        link_dynamic: settings.link_dynamic,
        lto: settings.lto,
        strip: settings.strip,
        backend,
        target_cpu: settings.target_cpu.clone(),
    };
    compile(&Session::new(), mir, interner, &opts).expect("compile concurrent smoke program");
}

fn sidecar_object_path(bin: &Path) -> PathBuf {
    bin.with_extension(if cfg!(windows) { "obj" } else { "o" })
}

fn expect_compile_program_error(
    source: &str,
    backend: Backend,
    output_path: &Path,
    settings: &AotTestSettings,
) -> String {
    let src_path = output_path.with_extension("fdn");
    fs::write(&src_path, source).expect("write concurrent smoke source");
    let FrontendOutput { interner, mir, .. } =
        compile_file_to_mir(&src_path).expect("compile source to MIR");
    let opts = CompileOptions {
        input: src_path,
        output: Some(output_path.to_path_buf()),
        mode: ExecutionMode::Build,
        emit: if settings.emit_obj {
            vec![EmitKind::Obj]
        } else {
            vec![]
        },
        trace: fidan_driver::TraceMode::None,
        max_errors: None,
        jit_threshold: 0,
        strict_mode: false,
        replay_inputs: vec![],
        program_args: vec![],
        suppress: vec![],
        sandbox: None,
        opt_level: settings.opt_level,
        extra_lib_dirs: vec![],
        link_dynamic: settings.link_dynamic,
        lto: settings.lto,
        strip: settings.strip,
        backend,
        target_cpu: settings.target_cpu.clone(),
    };
    compile(&Session::new(), mir, interner, &opts)
        .expect_err("expected compile to fail")
        .to_string()
}

fn run_compiled_binary(bin: &Path, expected_stdout_fragment: &str) {
    let output = Command::new(bin)
        .output()
        .expect("run compiled concurrent smoke binary");
    assert!(
        output.status.success(),
        "compiled concurrent smoke binary failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(expected_stdout_fragment),
        "expected compiled program output to contain {expected_stdout_fragment:?}, got:\n{}",
        stdout,
    );
}

fn run_compiled_binary_clean(bin: &Path, expected_stdout_fragment: &str) {
    let output = Command::new(bin)
        .output()
        .expect("run compiled concurrent smoke binary");
    assert!(
        output.status.success(),
        "compiled concurrent smoke binary failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(expected_stdout_fragment),
        "expected compiled program output to contain {expected_stdout_fragment:?}, got:\n{}",
        stdout,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "expected compiled program stderr to stay empty, got:\n{}",
        stderr,
    );
}

fn run_compiled_binary_with_input_clean(
    bin: &Path,
    input: &str,
    expected_stdout_fragments: &[&str],
) {
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn compiled concurrent smoke binary with input");
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .expect("write stdin for compiled concurrent smoke binary");
    }
    let output = child
        .wait_with_output()
        .expect("wait for compiled concurrent smoke binary with input");
    assert!(
        output.status.success(),
        "compiled concurrent smoke binary failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for fragment in expected_stdout_fragments {
        assert!(
            stdout.contains(fragment),
            "expected compiled program output to contain {fragment:?}, got:\n{}",
            stdout,
        );
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "expected compiled program stderr to stay empty, got:\n{}",
        stderr,
    );
}

fn run_compiled_binary_expect_failure(bin: &Path, expected_stderr_fragment: &str) {
    let output = Command::new(bin)
        .output()
        .expect("run compiled concurrent smoke binary expecting failure");
    assert!(
        !output.status.success(),
        "expected compiled concurrent smoke binary to fail:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(expected_stderr_fragment),
        "expected compiled failure stderr to contain {expected_stderr_fragment:?}, got:\n{}",
        stderr,
    );
}

fn run_compiled_binary_clean_n_times(bin: &Path, expected_stdout_fragment: &str, runs: usize) {
    for attempt in 0..runs {
        let output = Command::new(bin)
            .output()
            .expect("run compiled concurrent smoke binary");
        assert!(
            output.status.success(),
            "compiled concurrent smoke binary failed on run {}:\nstdout:\n{}\nstderr:\n{}",
            attempt + 1,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(expected_stdout_fragment),
            "expected compiled program output to contain {expected_stdout_fragment:?} on run {}, got:\n{}",
            attempt + 1,
            stdout,
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.trim().is_empty(),
            "expected compiled program stderr to stay empty on run {}, got:\n{}",
            attempt + 1,
            stderr,
        );
    }
}

fn llvm_available() -> bool {
    resolve_fidan_home()
        .ok()
        .and_then(|home| installed_llvm_toolchains(&home).ok())
        .is_some_and(|toolchains| !toolchains.is_empty())
}

#[test]
fn shared_update_is_atomic_across_aot_backends() {
    let sandbox = temp_dir("fidan_shared_update");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM Shared.update regression: no installed LLVM toolchain");
            continue;
        }
        let output = sandbox.join(format!(
            "shared-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/shared_update_regression.fdn"),
            backend,
            &output,
        );
        for _ in 0..10 {
            run_compiled_binary_clean(&output, "shared update ok");
        }
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn release_semantics_across_aot_backends() {
    let sandbox = temp_dir("fidan_release_semantics");
    // Windows image scanners can retain an exited executable's handle. Keep
    // ignored build artifacts separate from the sandbox whose cleanup we check.
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create semantic artifact directory");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let output = artifacts.join(format!(
            "semantics-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/release_semantics_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "release semantics ok");
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn stdlib_callable_arity_across_aot_backends() {
    let sandbox = temp_dir("fidan_stdlib_callable_arity");
    // Windows image scanners can retain an exited executable's handle. Keep
    // ignored build artifacts separate from the sandbox whose cleanup we check.
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create stdlib arity artifact directory");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let output = artifacts.join(format!("arity-{backend:?}{}", std::env::consts::EXE_SUFFIX));
        compile_program(
            include_str!("../../../test/examples/stdlib_callable_arity_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "stdlib callable arity ok");
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn strength_reduction_preserves_values_and_types_across_aot_backends() {
    let sandbox = temp_dir("fidan_strength_reduction");
    // Keep executable artifacts outside the data sandbox: Windows image scanners
    // can retain handles after a successful process exit.
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create optimizer artifact directory");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM optimizer regression: no installed LLVM toolchain");
            continue;
        }
        let output = artifacts.join(format!(
            "optimizer-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/strength_reduction_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "strength reduction ok");
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn integer_arithmetic_reports_consistent_errors_across_aot_backends() {
    let sandbox = temp_dir("fidan_integer_arithmetic");
    // Executables can remain locked by Windows image scanning after exit.
    // Keep build artifacts under target and clean the source/data sandbox.
    let artifact_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().unwrap());
    fs::create_dir_all(&artifact_dir).expect("create integer artifacts");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM integer regression: no installed LLVM toolchain");
            continue;
        }
        let output = artifact_dir.join(format!(
            "integers-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/integer_overflow_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "integer arithmetic ok");
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn string_receiver_unicode_and_bounds_across_aot_backends() {
    let sandbox = temp_dir("fidan_string_receivers");
    let output = sandbox.join(if cfg!(windows) {
        "strings.exe"
    } else {
        "strings"
    });
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM string regression: no installed LLVM toolchain");
            continue;
        }
        compile_program(
            include_str!("../../../test/examples/string_receiver_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "string receivers ok");
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn boolean_negation_is_logical_across_aot_backends() {
    let sandbox = temp_dir("fidan_boolean_negation");
    // Keep executable artifacts out of the checked data sandbox: Windows may
    // retain an image handle after process exit.
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create boolean artifact directory");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM boolean regression: no installed LLVM toolchain");
            continue;
        }
        let output = artifacts.join(format!(
            "booleans-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/boolean_negation_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "boolean negation ok");
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn syntax_reference_parallel_results_are_deterministic() {
    let sandbox = temp_dir("fidan_syntax_reference");
    let output = sandbox.join(if cfg!(windows) {
        "syntax.exe"
    } else {
        "syntax"
    });
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM syntax reference regression: no installed LLVM toolchain");
            continue;
        }
        compile_program(include_str!("../../../test/syntax.fdn"), backend, &output);
        for _ in 0..20 {
            run_compiled_binary_clean(&output, "All done!");
        }
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn slicing_cranelift_aot_regression() {
    let sandbox = temp_dir("fidan_slice_cranelift");
    let output = sandbox.join(if cfg!(windows) {
        "slicing.exe"
    } else {
        "slicing"
    });
    compile_program(
        include_str!("../../../test/examples/slice_regression.fdn"),
        Backend::Cranelift,
        &output,
    );
    run_compiled_binary_clean(&output, "slicing ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn slicing_llvm_aot_regression() {
    if !llvm_available() {
        eprintln!("skipping LLVM slicing regression: no installed LLVM toolchain");
        return;
    }
    let sandbox = temp_dir("fidan_slice_llvm");
    let output = sandbox.join(if cfg!(windows) {
        "slicing.exe"
    } else {
        "slicing"
    });
    compile_program(
        include_str!("../../../test/examples/slice_regression.fdn"),
        Backend::Llvm,
        &output,
    );
    run_compiled_binary_clean(&output, "slicing ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn slicing_aot_rejects_invalid_components() {
    let sandbox = temp_dir("fidan_slice_invalid");
    let output = sandbox.join(if cfg!(windows) {
        "slicing.exe"
    } else {
        "slicing"
    });
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("skipping LLVM invalid slicing regression: no installed LLVM toolchain");
            continue;
        }
        for (source, message) in [
            (r#"var result = "abc"[::0]"#, "slice step cannot be zero"),
            (
                "var items = [1]\nitems[-2] = 7",
                "list index -2 out of range",
            ),
            (
                "var size = len(0...9223372036854775807)",
                "range length cannot be represented",
            ),
            (
                r#"action bad returns dynamic { return "x" }
var result = "abc"[::bad()]"#,
                "slice step must be an integer",
            ),
        ] {
            compile_program(source, backend, &output);
            run_compiled_binary_expect_failure(&output, message);
        }
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn concurrent_cranelift_aot_same_thread_ok() {
    let sandbox = temp_dir("fidan_concurrent_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("concurrent_smoke.exe")
    } else {
        sandbox.join("concurrent_smoke")
    };
    compile_program(concurrent_source(), Backend::Cranelift, &output);
    run_compiled_binary(&output, "200000");
    remove_native_fixtures(&sandbox);
}

#[test]
fn concurrent_llvm_aot_same_thread_ok() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM concurrent AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_concurrent_llvm");
    let output = if cfg!(windows) {
        sandbox.join("concurrent_smoke.exe")
    } else {
        sandbox.join("concurrent_smoke")
    };
    compile_program(concurrent_source(), Backend::Llvm, &output);
    run_compiled_binary(&output, "200000");
    remove_native_fixtures(&sandbox);
}

#[test]
fn spawn_cranelift_aot_defers_until_await() {
    let sandbox = temp_dir("fidan_spawn_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("spawn_smoke.exe")
    } else {
        sandbox.join("spawn_smoke")
    };
    compile_program(spawn_source(), Backend::Cranelift, &output);
    run_compiled_binary(&output, "2");
    remove_native_fixtures(&sandbox);
}

#[test]
fn spawn_llvm_aot_defers_until_await() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM spawn AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_spawn_llvm");
    let output = if cfg!(windows) {
        sandbox.join("spawn_smoke.exe")
    } else {
        sandbox.join("spawn_smoke")
    };
    compile_program(spawn_source(), Backend::Llvm, &output);
    run_compiled_binary(&output, "2");
    remove_native_fixtures(&sandbox);
}

#[test]
fn weak_shared_cranelift_aot_round_trip_ok() {
    let sandbox = temp_dir("fidan_weak_shared_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("weak_shared_smoke.exe")
    } else {
        sandbox.join("weak_shared_smoke")
    };
    compile_program(weak_shared_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "weak-ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn weak_shared_llvm_aot_round_trip_ok() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM weak-shared smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_weak_shared_llvm");
    let output = if cfg!(windows) {
        sandbox.join("weak_shared_smoke.exe")
    } else {
        sandbox.join("weak_shared_smoke")
    };
    compile_program(weak_shared_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "weak-ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn concurrent_cranelift_aot_scheduler_yields_across_spawn_await() {
    let sandbox = temp_dir("fidan_scheduler_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("scheduler_smoke.exe")
    } else {
        sandbox.join("scheduler_smoke")
    };
    compile_program(scheduler_source(), Backend::Cranelift, &output);
    run_compiled_binary(&output, "1234");
    remove_native_fixtures(&sandbox);
}

#[test]
fn concurrent_llvm_aot_scheduler_yields_across_spawn_await() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM scheduler AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_scheduler_llvm");
    let output = if cfg!(windows) {
        sandbox.join("scheduler_smoke.exe")
    } else {
        sandbox.join("scheduler_smoke")
    };
    compile_program(scheduler_source(), Backend::Llvm, &output);
    run_compiled_binary(&output, "1234");
    remove_native_fixtures(&sandbox);
}

#[test]
fn object_method_cranelift_aot_preserves_object_args() {
    let sandbox = temp_dir("fidan_object_method_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("object_method_smoke.exe")
    } else {
        sandbox.join("object_method_smoke")
    };
    compile_program(object_method_source(), Backend::Cranelift, &output);
    run_compiled_binary(&output, "5");
    remove_native_fixtures(&sandbox);
}

#[test]
fn object_method_llvm_aot_preserves_object_args() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM object-method AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_object_method_llvm");
    let output = if cfg!(windows) {
        sandbox.join("object_method_smoke.exe")
    } else {
        sandbox.join("object_method_smoke")
    };
    compile_program(object_method_source(), Backend::Llvm, &output);
    run_compiled_binary(&output, "5");
    remove_native_fixtures(&sandbox);
}

#[test]
fn stdlib_function_values_cranelift_aot_are_callable() {
    let sandbox = temp_dir("fidan_stdlib_fn_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("stdlib_fn_smoke.exe")
    } else {
        sandbox.join("stdlib_fn_smoke")
    };
    compile_program(stdlib_function_value_source(), Backend::Cranelift, &output);
    run_compiled_binary(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn stdlib_function_values_llvm_aot_are_callable() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM stdlib function-value AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_stdlib_fn_llvm");
    let output = if cfg!(windows) {
        sandbox.join("stdlib_fn_smoke.exe")
    } else {
        sandbox.join("stdlib_fn_smoke")
    };
    compile_program(stdlib_function_value_source(), Backend::Llvm, &output);
    run_compiled_binary(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn builtin_asserts_cranelift_aot_do_not_fall_through_to_builtin_stderr() {
    let sandbox = temp_dir("fidan_builtin_asserts_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("builtin_asserts_smoke.exe")
    } else {
        sandbox.join("builtin_asserts_smoke")
    };
    compile_program(builtin_assert_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn builtin_asserts_llvm_aot_do_not_crash_or_fall_through() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM builtin assert AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_builtin_asserts_llvm");
    let output = if cfg!(windows) {
        sandbox.join("builtin_asserts_smoke.exe")
    } else {
        sandbox.join("builtin_asserts_smoke")
    };
    compile_program(builtin_assert_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn parallel_reduce_cranelift_aot_uses_initial_then_callback_order() {
    let sandbox = temp_dir("fidan_parallel_reduce_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("parallel_reduce_smoke.exe")
    } else {
        sandbox.join("parallel_reduce_smoke")
    };
    compile_program(parallel_reduce_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "10");
    remove_native_fixtures(&sandbox);
}

#[test]
fn parallel_reduce_top_level_cranelift_aot_uses_callback_as_third_arg() {
    let sandbox = temp_dir("fidan_parallel_reduce_top_level_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("parallel_reduce_top_level_smoke.exe")
    } else {
        sandbox.join("parallel_reduce_top_level_smoke")
    };
    compile_program(
        parallel_reduce_top_level_source(),
        Backend::Cranelift,
        &output,
    );
    run_compiled_binary_clean(&output, "10");
    remove_native_fixtures(&sandbox);
}

#[test]
fn scalar_conversions_cranelift_aot_round_trip_cleanly() {
    let sandbox = temp_dir("fidan_scalar_conversions_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("scalar_conversions_smoke.exe")
    } else {
        sandbox.join("scalar_conversions_smoke")
    };
    compile_program(scalar_conversion_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn percent_compound_assign_cranelift_aot_round_trip_cleanly() {
    let sandbox = temp_dir("fidan_percent_assign_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("percent_assign_smoke.exe")
    } else {
        sandbox.join("percent_assign_smoke")
    };
    compile_program(percent_assign_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn time_formatting_cranelift_aot_matches_stdlib_contract() {
    let sandbox = temp_dir("fidan_time_formatting_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("time_formatting_smoke.exe")
    } else {
        sandbox.join("time_formatting_smoke")
    };
    compile_program(time_format_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn default_args_llvm_aot_fill_missing_parameters() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM default-arg AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_default_args_llvm");
    let output = if cfg!(windows) {
        sandbox.join("default_args_smoke.exe")
    } else {
        sandbox.join("default_args_smoke")
    };
    compile_program(default_args_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn percent_compound_assign_llvm_aot_round_trip_cleanly() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM percent-assign AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_percent_assign_llvm");
    let output = if cfg!(windows) {
        sandbox.join("percent_assign_smoke.exe")
    } else {
        sandbox.join("percent_assign_smoke")
    };
    compile_program(percent_assign_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn repeated_cranelift_aot_runs_keep_dynamic_asserts_stable() {
    let sandbox = temp_dir("fidan_repeated_asserts_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("repeated_asserts_smoke.exe")
    } else {
        sandbox.join("repeated_asserts_smoke")
    };
    compile_program(repeated_assert_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean_n_times(&output, "ok", 12);
    remove_native_fixtures(&sandbox);
}

#[test]
fn branching_input_loop_cranelift_aot_survives_invalid_then_exit() {
    let sandbox = temp_dir("fidan_branch_input_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("branch_input.exe")
    } else {
        sandbox.join("branch_input")
    };
    compile_program(branching_input_loop_source(), Backend::Cranelift, &output);
    run_compiled_binary_with_input_clean(&output, "bad\nexit\n", &["bad", "bye"]);
    remove_native_fixtures(&sandbox);
}

#[test]
fn branching_input_loop_llvm_aot_survives_invalid_then_exit() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM branch-input AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_branch_input_llvm");
    let output = if cfg!(windows) {
        sandbox.join("branch_input.exe")
    } else {
        sandbox.join("branch_input")
    };
    compile_program(branching_input_loop_source(), Backend::Llvm, &output);
    run_compiled_binary_with_input_clean(&output, "bad\nexit\n", &["bad", "bye"]);
    remove_native_fixtures(&sandbox);
}

#[test]
fn collections_helpers_cranelift_aot_match_interpreter_contract() {
    let sandbox = temp_dir("fidan_collections_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("collections_smoke.exe")
    } else {
        sandbox.join("collections_smoke")
    };
    compile_program(collections_helpers_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn collections_helpers_llvm_aot_match_interpreter_contract() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM collections AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_collections_llvm");
    let output = if cfg!(windows) {
        sandbox.join("collections_smoke.exe")
    } else {
        sandbox.join("collections_smoke")
    };
    compile_program(collections_helpers_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn hashset_cranelift_aot_matches_interpreter_contract() {
    let sandbox = temp_dir("fidan_hashset_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("hashset_smoke.exe")
    } else {
        sandbox.join("hashset_smoke")
    };
    compile_program(hashset_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn hashset_llvm_aot_matches_interpreter_contract() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM hashset AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_hashset_llvm");
    let output = if cfg!(windows) {
        sandbox.join("hashset_smoke.exe")
    } else {
        sandbox.join("hashset_smoke")
    };
    compile_program(hashset_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn iterable_for_cranelift_aot_supports_hashsets_and_tuples() {
    let sandbox = temp_dir("fidan_iterable_loop_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("iterable_loop.exe")
    } else {
        sandbox.join("iterable_loop")
    };
    compile_program(iterable_loop_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn iterable_for_llvm_aot_supports_hashsets_and_tuples() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM iterable-loop AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_iterable_loop_llvm");
    let output = if cfg!(windows) {
        sandbox.join("iterable_loop.exe")
    } else {
        sandbox.join("iterable_loop")
    };
    compile_program(iterable_loop_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn hashset_constructor_cranelift_aot_reports_runtime_error_for_invalid_dynamic_input() {
    let sandbox = temp_dir("fidan_hashset_invalid_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("hashset_invalid.exe")
    } else {
        sandbox.join("hashset_invalid")
    };
    compile_program(
        invalid_hashset_constructor_source(),
        Backend::Cranelift,
        &output,
    );
    run_compiled_binary_expect_failure(
        &output,
        "hashset(items) expects a list or hashset, got integer",
    );
    remove_native_fixtures(&sandbox);
}

#[test]
fn hashset_constructor_llvm_aot_reports_runtime_error_for_invalid_dynamic_input() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM invalid hashset constructor smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_hashset_invalid_llvm");
    let output = if cfg!(windows) {
        sandbox.join("hashset_invalid.exe")
    } else {
        sandbox.join("hashset_invalid")
    };
    compile_program(invalid_hashset_constructor_source(), Backend::Llvm, &output);
    run_compiled_binary_expect_failure(
        &output,
        "hashset(items) expects a list or hashset, got integer",
    );
    remove_native_fixtures(&sandbox);
}

#[test]
fn json_roundtrip_cranelift_aot_preserves_typed_dict_keys_and_hashsets() {
    let sandbox = temp_dir("fidan_json_roundtrip_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("json_roundtrip.exe")
    } else {
        sandbox.join("json_roundtrip")
    };
    let dict_path = sandbox.join("typed_dict.json");
    let set_path = sandbox.join("hashset.json");
    let source = json_roundtrip_source(
        &dict_path.display().to_string().replace('\\', "/"),
        &set_path.display().to_string().replace('\\', "/"),
    );
    compile_program(&source, Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn json_roundtrip_llvm_aot_preserves_typed_dict_keys_and_hashsets() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM json roundtrip smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_json_roundtrip_llvm");
    let output = if cfg!(windows) {
        sandbox.join("json_roundtrip.exe")
    } else {
        sandbox.join("json_roundtrip")
    };
    let dict_path = sandbox.join("typed_dict.json");
    let set_path = sandbox.join("hashset.json");
    let source = json_roundtrip_source(
        &dict_path.display().to_string().replace('\\', "/"),
        &set_path.display().to_string().replace('\\', "/"),
    );
    compile_program(&source, Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn io_runtime_error_cranelift_aot_is_catchable() {
    let sandbox = temp_dir("fidan_io_runtime_error_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("io_runtime_error_smoke.exe")
    } else {
        sandbox.join("io_runtime_error_smoke")
    };
    let missing = sandbox.join("missing.txt");
    let source = io_runtime_error_catch_source(&missing.display().to_string().replace('\\', "/"));
    compile_program(&source, Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "io-caught");
    remove_native_fixtures(&sandbox);
}

#[test]
fn io_runtime_error_llvm_aot_is_catchable() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM IO runtime error smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_io_runtime_error_llvm");
    let output = if cfg!(windows) {
        sandbox.join("io_runtime_error_smoke.exe")
    } else {
        sandbox.join("io_runtime_error_smoke")
    };
    let missing = sandbox.join("missing.txt");
    let source = io_runtime_error_catch_source(&missing.display().to_string().replace('\\', "/"));
    compile_program(&source, Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "io-caught");
    remove_native_fixtures(&sandbox);
}

#[test]
fn json_runtime_error_cranelift_aot_reports_unhandled_failure() {
    let sandbox = temp_dir("fidan_json_runtime_error_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("json_runtime_error_smoke.exe")
    } else {
        sandbox.join("json_runtime_error_smoke")
    };
    let missing = sandbox.join("missing.json");
    let source =
        json_runtime_error_unhandled_source(&missing.display().to_string().replace('\\', "/"));
    compile_program(&source, Backend::Cranelift, &output);
    run_compiled_binary_expect_failure(&output, "R3001");
    remove_native_fixtures(&sandbox);
}

#[test]
fn json_runtime_error_llvm_aot_reports_unhandled_failure() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM JSON runtime error smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_json_runtime_error_llvm");
    let output = if cfg!(windows) {
        sandbox.join("json_runtime_error_smoke.exe")
    } else {
        sandbox.join("json_runtime_error_smoke")
    };
    let missing = sandbox.join("missing.json");
    let source =
        json_runtime_error_unhandled_source(&missing.display().to_string().replace('\\', "/"));
    compile_program(&source, Backend::Llvm, &output);
    run_compiled_binary_expect_failure(&output, "R3001");
    remove_native_fixtures(&sandbox);
}

#[test]
fn tuple_literals_cranelift_aot_preserve_tuple_runtime_contract() {
    let sandbox = temp_dir("fidan_tuple_literal_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("tuple_literal_smoke.exe")
    } else {
        sandbox.join("tuple_literal_smoke")
    };
    compile_program(tuple_literal_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn tuple_literals_llvm_aot_preserve_tuple_runtime_contract() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM tuple-literal AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_tuple_literal_llvm");
    let output = if cfg!(windows) {
        sandbox.join("tuple_literal_smoke.exe")
    } else {
        sandbox.join("tuple_literal_smoke")
    };
    compile_program(tuple_literal_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn async_std_cranelift_aot_supports_pending_combinators() {
    let sandbox = temp_dir("fidan_async_std_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("async_std_smoke.exe")
    } else {
        sandbox.join("async_std_smoke")
    };
    compile_program(async_std_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn async_std_llvm_aot_supports_pending_combinators() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM async std AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_async_std_llvm");
    let output = if cfg!(windows) {
        sandbox.join("async_std_smoke.exe")
    } else {
        sandbox.join("async_std_smoke")
    };
    compile_program(async_std_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn raw_string_cranelift_aot_stays_literal() {
    let sandbox = temp_dir("fidan_raw_string_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("raw_string_smoke.exe")
    } else {
        sandbox.join("raw_string_smoke")
    };
    compile_program(raw_string_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn raw_string_llvm_aot_stays_literal() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM raw-string AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_raw_string_llvm");
    let output = if cfg!(windows) {
        sandbox.join("raw_string_smoke.exe")
    } else {
        sandbox.join("raw_string_smoke")
    };
    compile_program(raw_string_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn multiline_strings_cranelift_aot_round_trip_cleanly() {
    let sandbox = temp_dir("fidan_multiline_strings_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("multiline_strings_smoke.exe")
    } else {
        sandbox.join("multiline_strings_smoke")
    };
    compile_program(multiline_string_source(), Backend::Cranelift, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn multiline_strings_llvm_aot_round_trip_cleanly() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM multiline-string AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_multiline_strings_llvm");
    let output = if cfg!(windows) {
        sandbox.join("multiline_strings_smoke.exe")
    } else {
        sandbox.join("multiline_strings_smoke")
    };
    compile_program(multiline_string_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn top_level_scalar_globals_cranelift_aot_round_trip_cleanly() {
    let sandbox = temp_dir("fidan_top_level_scalar_globals_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("top_level_scalar_globals.exe")
    } else {
        sandbox.join("top_level_scalar_globals")
    };
    compile_program(
        top_level_scalar_globals_source(),
        Backend::Cranelift,
        &output,
    );
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn top_level_scalar_globals_llvm_aot_round_trip_cleanly() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM top-level scalar-global AOT smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_top_level_scalar_globals_llvm");
    let output = if cfg!(windows) {
        sandbox.join("top_level_scalar_globals.exe")
    } else {
        sandbox.join("top_level_scalar_globals")
    };
    compile_program(top_level_scalar_globals_source(), Backend::Llvm, &output);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn cranelift_aot_accepts_target_cpu_native() {
    let sandbox = temp_dir("fidan_target_cpu_native_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_native.exe")
    } else {
        sandbox.join("target_cpu_native")
    };
    let settings = AotTestSettings {
        target_cpu: Some("native".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn cranelift_aot_accepts_target_cpu_generic() {
    let sandbox = temp_dir("fidan_target_cpu_generic_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_generic.exe")
    } else {
        sandbox.join("target_cpu_generic")
    };
    let settings = AotTestSettings {
        target_cpu: Some("generic".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn cranelift_aot_accepts_custom_target_cpu_preset() {
    let sandbox = temp_dir("fidan_target_cpu_custom_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_custom.exe")
    } else {
        sandbox.join("target_cpu_custom")
    };
    let settings = AotTestSettings {
        target_cpu: Some("haswell".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn cranelift_aot_accepts_custom_target_cpu_feature_aliases() {
    let sandbox = temp_dir("fidan_target_cpu_custom_features_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_custom_features.exe")
    } else {
        sandbox.join("target_cpu_custom_features")
    };
    let settings = AotTestSettings {
        target_cpu: Some("generic,+sse3,+ssse3,+sse4.1,+popcnt".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn cranelift_aot_rejects_unknown_target_cpu_feature() {
    let sandbox = temp_dir("fidan_target_cpu_bad_feature_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_bad_feature.exe")
    } else {
        sandbox.join("target_cpu_bad_feature")
    };
    let settings = AotTestSettings {
        target_cpu: Some("generic,+totally_fake_feature".to_string()),
        ..Default::default()
    };
    let error = expect_compile_program_error(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    assert!(
        error.contains("target CPU feature `totally_fake_feature`"),
        "unexpected error: {error}"
    );
    remove_native_fixtures(&sandbox);
}

#[test]
fn llvm_aot_accepts_target_cpu_generic() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM generic target-cpu smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_target_cpu_generic_llvm");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_generic.exe")
    } else {
        sandbox.join("target_cpu_generic")
    };
    let settings = AotTestSettings {
        target_cpu: Some("generic".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(builtin_assert_source(), Backend::Llvm, &output, &settings);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn llvm_aot_accepts_target_cpu_native() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM native target-cpu smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_target_cpu_native_llvm");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_native.exe")
    } else {
        sandbox.join("target_cpu_native")
    };
    let settings = AotTestSettings {
        target_cpu: Some("native".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(builtin_assert_source(), Backend::Llvm, &output, &settings);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn llvm_aot_accepts_custom_target_cpu_spec() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM custom target-cpu smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_target_cpu_custom_llvm");
    let output = if cfg!(windows) {
        sandbox.join("target_cpu_custom.exe")
    } else {
        sandbox.join("target_cpu_custom")
    };
    let settings = AotTestSettings {
        target_cpu: Some("x86-64,+sse2".to_string()),
        ..Default::default()
    };
    compile_program_with_settings(builtin_assert_source(), Backend::Llvm, &output, &settings);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn cranelift_aot_emit_obj_keeps_object_sidecar() {
    let sandbox = temp_dir("fidan_emit_obj_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("emit_obj.exe")
    } else {
        sandbox.join("emit_obj")
    };
    let settings = AotTestSettings {
        emit_obj: true,
        ..Default::default()
    };
    compile_program_with_settings(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    run_compiled_binary_clean(&output, "ok");
    assert!(
        sidecar_object_path(&output).is_file(),
        "expected object sidecar at `{}`",
        sidecar_object_path(&output).display()
    );
    remove_native_fixtures(&sandbox);
}

#[test]
fn llvm_aot_emit_obj_keeps_object_sidecar() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM emit-obj smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_emit_obj_llvm");
    let output = if cfg!(windows) {
        sandbox.join("emit_obj.exe")
    } else {
        sandbox.join("emit_obj")
    };
    let settings = AotTestSettings {
        emit_obj: true,
        ..Default::default()
    };
    compile_program_with_settings(builtin_assert_source(), Backend::Llvm, &output, &settings);
    run_compiled_binary_clean(&output, "ok");
    assert!(
        sidecar_object_path(&output).is_file(),
        "expected object sidecar at `{}`",
        sidecar_object_path(&output).display()
    );
    #[cfg(target_os = "linux")]
    {
        // The official Linux driver defaults to PIE: ELF e_type must be ET_DYN.
        let image = fs::read(&output).expect("read linked ELF executable");
        assert_eq!(image.get(..4), Some(b"\x7fELF".as_slice()));
        assert_eq!(
            image.get(16..18),
            Some([3, 0].as_slice()),
            "Linux LLVM output must preserve PIE"
        );
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn cranelift_aot_lto_full_smoke() {
    let sandbox = temp_dir("fidan_lto_full_cranelift");
    let output = if cfg!(windows) {
        sandbox.join("lto_full.exe")
    } else {
        sandbox.join("lto_full")
    };
    let settings = AotTestSettings {
        lto: LtoMode::Full,
        ..Default::default()
    };
    compile_program_with_settings(
        builtin_assert_source(),
        Backend::Cranelift,
        &output,
        &settings,
    );
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn llvm_aot_lto_full_smoke() {
    if !llvm_available() {
        eprintln!(
            "skipping LLVM full-LTO smoke test because no compatible LLVM toolchain is installed"
        );
        return;
    }

    let sandbox = temp_dir("fidan_lto_full_llvm");
    let output = if cfg!(windows) {
        sandbox.join("lto_full.exe")
    } else {
        sandbox.join("lto_full")
    };
    let settings = AotTestSettings {
        lto: LtoMode::Full,
        ..Default::default()
    };
    compile_program_with_settings(builtin_assert_source(), Backend::Llvm, &output, &settings);
    run_compiled_binary_clean(&output, "ok");
    remove_native_fixtures(&sandbox);
}

#[test]
fn operator_builtin_parity_across_aot_backends() {
    let sandbox = temp_dir("fidan_operator_builtin_parity");
    // Windows image scanners can retain an exited executable's handle. Keep
    // ignored build artifacts separate from the sandbox whose cleanup we check.
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create operator builtin parity artifact directory");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let output = artifacts.join(format!(
            "operators-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/operator_builtin_parity_regression.fdn"),
            backend,
            &output,
        );
        run_compiled_binary_clean(&output, "operator builtin parity ok");
        for (index, source) in [
            "var a oftype flexible = \"oops\"\nvar b oftype flexible = 3\nprint(a & b)",
            "var a oftype flexible = 1.5\nvar b oftype flexible = 4\nprint(a..b)",
            "var a oftype flexible = 42\nprint(not a)",
            "print(integer(\"abc\"))",
            "print(float(\"abc\"))",
            "print(len(42))",
        ]
        .iter()
        .enumerate()
        {
            let failure = artifacts.join(format!(
                "failure-{backend:?}-{index}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program(source, backend, &failure);
            run_compiled_binary_expect_failure(&failure, "R0001");
        }
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn core_builtin_parity_across_aot_backends() {
    let sandbox = temp_dir("fidan_core_builtin_parity");
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create core builtin artifacts");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let output = artifacts.join(format!("core-{backend:?}{}", std::env::consts::EXE_SUFFIX));
        // Keep intentional stderr output in this test, since example sweeps
        // require successful examples to have an empty stderr stream.
        let source = format!(
            "{}\nvar errorPrinter = erase(eprint)\neprint()\nerrorPrinter()\neprint(\"matrix\", 1, true)\nerrorPrinter(\"erased\", 2, false)",
            include_str!("../../../test/examples/core_builtin_parity_regression.fdn")
        );
        compile_program(&source, backend, &output);
        let result = Command::new(&output).output().expect("run builtin matrix");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).replace("\r\n", "\n"),
            "\n\ncore builtin parity ok\nmatrix 1 true\n"
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stderr).replace("\r\n", "\n"),
            "\n\nmatrix 1 true\nerased 2 false\n"
        );
        for (index, source) in [
            "var invalid oftype flexible = 42\nprint(hashset(invalid))",
            "var invalid oftype flexible = 42\nprint(WeakShared(invalid))",
            "var callback oftype action = hashset\nprint(callback(42))",
            "var callback oftype flexible = WeakShared\nprint(callback(42))",
            // Exact core assertion equality must not use std.test's tolerance.
            "assert_eq(1.0, 1.0 + 0.0000000000005)",
            "var callback oftype action = assert_eq\ncallback(1.0, 1.0 + 0.0000000000005)",
            "assert(false, \"custom assertion message\")",
            "var callback oftype action = assert\ncallback(false, \"custom assertion message\")",
        ]
        .iter()
        .enumerate()
        {
            let failure = artifacts.join(format!(
                "failure-{backend:?}-{index}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program(source, backend, &failure);
            run_compiled_binary_expect_failure(
                &failure,
                if index < 4 {
                    "R0001"
                } else if index < 6 {
                    "assertEq failed"
                } else {
                    "custom assertion message"
                },
            );
        }
        for (index, expression) in ["input()", "reader()"].iter().enumerate() {
            let source = format!(
                r#"var reader oftype action = input
var caught = false
attempt {{
    var value = {expression}
    assert(false)
}} catch error {{
    assert(error.contains("R0001"))
    assert(error.contains("failed to read input"))
    caught = true
}}
assert_eq(caught, true)
print("input error caught")"#
            );
            let binary = artifacts.join(format!(
                "input-error-{backend:?}-{index}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program(&source, backend, &binary);
            let mut child = Command::new(&binary)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn input failure");
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"\xff\n")
                .expect("send invalid UTF-8");
            let result = child.wait_with_output().expect("wait for input failure");
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&result.stdout).trim(),
                "input error caught"
            );
            assert!(result.stderr.is_empty());
        }
        let input_source = r#"var reader oftype action = input
assert_eq(input(), "one")
assert_eq(reader(), "two")
assert_eq(input(nothing), "three")
assert_eq(reader("prompt>"), "four\r")
assert_eq(input(), "")
assert_eq(reader(), "")
print("input success ok")"#;
        let binary = artifacts.join(format!(
            "input-success-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(input_source, backend, &binary);
        run_compiled_binary_with_input_clean(
            &binary,
            "one\r\ntwo\nthree\nfour\r",
            &["nothingprompt>input success ok"],
        );
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn optional_assertion_messages_across_aot_backends() {
    let sandbox = temp_dir("fidan_assertion_messages");
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().expect("sandbox name"));
    fs::create_dir_all(&artifacts).expect("create assertion message artifacts");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        for (index, (source, expected)) in [
            ("assert_eq(1, 2)", "assertEq failed: 1 != 2"),
            ("assert_ne(1, 1)", "assertNe failed: both are 1"),
            ("assert_eq(1, 2, \"custom eq\")", "custom eq"),
            ("assert_ne(1, 1, \"custom ne\")", "custom ne"),
            ("var callback oftype action = erase(assert_eq); callback(1, 2, \"custom erased eq\")", "custom erased eq"),
            ("var callback oftype action = erase(assert_ne); callback(1, 1, \"custom erased ne\")", "custom erased ne"),
            ("assertions.assertEq(1, 2)", "expected `1` == `2`"),
            ("assertions.assertNe(1, 1)", "expected `1` != `1`"),
            ("assertions.assertEq(1, 2, \"custom test eq\")", "custom test eq"),
            ("assertions.assert_eq(1, 2, \"custom test eq alias\")", "custom test eq alias"),
            ("assertions.assertNe(1, 1, \"custom test ne\")", "custom test ne"),
            ("assertions.assert_ne(1, 1, \"custom test ne alias\")", "custom test ne alias"),
            ("assert_eq(1.0, 1.0 + 0.0000000000005, \"custom exact eq\")", "custom exact eq"),
            ("assertions.assertNe(1.0, 1.0 + 0.0000000000005, \"custom tolerant ne\")", "custom tolerant ne"),
        ].iter().enumerate() {
            let source = format!("use std.test as assertions\naction erase with (certain value oftype flexible) returns flexible {{ if type(value) == \"nothing\" {{ return value }} return value }}\nattempt {{ {source} }} catch error {{ assert(false, \"unexpected catch\") }}");
            let output = artifacts.join(format!("assertion-{backend:?}-{index}{}", std::env::consts::EXE_SUFFIX));
            compile_program(&source, backend, &output);
            run_compiled_binary_expect_failure(&output, expected);
        }
    }
    remove_native_fixtures(&sandbox);
}

#[test]
fn callable_metadata_and_loop_exit_values_across_aot_backends() {
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/callable-regressions");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        for (name, source, marker) in [
            (
                "metadata",
                include_str!("../../../test/examples/callable_parameters_regression.fdn"),
                "callable parameters passed",
            ),
            (
                "loop-exits",
                include_str!("../../../test/examples/loop_exit_values_regression.fdn"),
                "loop exit values passed",
            ),
        ] {
            let binary = artifacts.join(format!(
                "{name}-{backend:?}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program(source, backend, &binary);
            run_compiled_binary_clean(&binary, marker);
        }
    }
}

#[test]
fn receiver_conversions_across_aot_backends() {
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/receiver-conversions");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = artifacts.join(format!(
            "conversions-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/receiver_conversion_regression.fdn"),
            backend,
            &binary,
        );
        run_compiled_binary_clean(&binary, "receiver conversions passed");
    }
}

#[test]
fn non_inlined_named_defaults_preserve_scalar_and_boxed_arguments() {
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/named-defaults");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = artifacts.join(format!(
            "named-defaults-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/named_defaults_regression.fdn"),
            backend,
            &binary,
        );
        run_compiled_binary_clean(&binary, "named defaults passed");
    }
}

#[test]
fn ordinary_dict_keys_do_not_forge_native_object_identity() {
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/object-brand");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = artifacts.join(format!(
            "object-brand-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/object_brand_regression.fdn"),
            backend,
            &binary,
        );
        run_compiled_binary_clean(&binary, "object brand passed");
    }
}

#[test]
fn mutable_shared_snapshots_across_aot_backends() {
    let artifacts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shared-snapshots");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = artifacts.join(format!(
            "shared-snapshots-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/shared_mutable_snapshot_regression.fdn"),
            backend,
            &binary,
        );
        run_compiled_binary_clean(&binary, "mutable shared snapshots passed");
    }
}

#[test]
fn parallel_global_snapshots_across_aot_backends() {
    let artifacts =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/parallel-global-snapshots");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = artifacts.join(format!(
            "global-snapshots-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/parallel_global_snapshot_regression.fdn"),
            backend,
            &binary,
        );
        run_compiled_binary_clean(&binary, "parallel global snapshots passed");
    }
}

#[test]
fn cooperative_pending_boundaries_across_aot_backends() {
    let artifacts =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/cooperative-pending-boundary");
    fs::create_dir_all(&artifacts).unwrap();
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = artifacts.join(format!(
            "pending-boundary-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(
            include_str!("../../../test/examples/cooperative_pending_boundary_regression.fdn"),
            backend,
            &binary,
        );
        run_compiled_binary_clean(&binary, "cooperative pending boundary passed");
    }
}

#[test]
fn declaration_and_expression_semantics_across_aot_backends() {
    let directory = temp_dir("fidan_declaration_semantics");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("SKIP LLVM declaration semantics: no compatible local helper");
            continue;
        }
        for (name, source, expected) in [
            (
                "decorators",
                include_str!("../../../test/examples/decorator_semantics_regression.fdn"),
                "decorator semantics passed",
            ),
            (
                "lambda",
                include_str!("../../../test/examples/lambda_contract_regression.fdn"),
                "lambda contracts passed",
            ),
            (
                "order",
                include_str!("../../../test/examples/evaluation_order_regression.fdn"),
                "evaluation order passed",
            ),
            (
                "imports",
                include_str!("../../../test/examples/decorator_import/main.fdn"),
                "imported decorator passed",
            ),
            (
                "object_signature",
                include_str!("../../../test/examples/object_signature_regression.fdn"),
                "object signatures and identity passed",
            ),
            (
                "callable_member",
                include_str!("../../../test/examples/callable_member_regression.fdn"),
                "callable members passed",
            ),
            (
                "named_method",
                include_str!("../../../test/examples/named_method_regression.fdn"),
                "named method binding passed",
            ),
            (
                "short_circuit",
                include_str!("../../../test/examples/short_circuit_regression.fdn"),
                "short circuit passed",
            ),
            (
                "receiver_pure",
                include_str!("../../../test/examples/receiver_pure_regression.fdn"),
                "pure receivers passed",
            ),
            (
                "receiver_catalog",
                include_str!("../../../test/examples/receiver_catalog_regression.fdn"),
                "receiver catalog passed",
            ),
            (
                "compiler_attributes",
                include_str!("../../../test/examples/compiler_attribute_regression.fdn"),
                "compiler attributes passed",
            ),
            (
                "receiver_callbacks",
                include_str!("../../../test/examples/receiver_callbacks_regression.fdn"),
                "receiver callbacks passed",
            ),
        ] {
            fs::write(
                directory.join("library.fdn"),
                include_str!("../../../test/examples/decorator_import/library.fdn"),
            )
            .unwrap();
            let output = directory.join(format!(
                "{name}-{backend:?}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program_with_settings(
                source,
                backend,
                &output,
                &AotTestSettings {
                    lto: if backend == Backend::Llvm {
                        LtoMode::Full
                    } else {
                        LtoMode::Off
                    },
                    ..AotTestSettings::default()
                },
            );
            run_compiled_binary_clean(&output, expected);
        }
    }
    remove_native_fixtures(&directory);
}

#[test]
fn short_circuit_preserves_runtime_effects_at_native_optimization_levels() {
    let directory = temp_dir("fidan_short_circuit_optimization");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("SKIP LLVM short-circuit optimization: no compatible local helper");
            continue;
        }
        for opt_level in [
            OptLevel::O0,
            OptLevel::O1,
            OptLevel::O2,
            OptLevel::O3,
            OptLevel::Os,
            OptLevel::Oz,
        ] {
            let output = directory.join(format!(
                "logical-{backend:?}-{opt_level:?}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program_with_settings(
                include_str!("../../../test/examples/short_circuit_regression.fdn"),
                backend,
                &output,
                &AotTestSettings {
                    opt_level,
                    lto: if backend == Backend::Llvm {
                        LtoMode::Full
                    } else {
                        LtoMode::Off
                    },
                    ..AotTestSettings::default()
                },
            );
            run_compiled_binary_clean(&output, "short circuit passed");
        }
    }
    remove_native_fixtures(&directory);
}

#[test]
fn unhandled_object_exception_messages_across_aot_backends() {
    let directory = temp_dir("fidan_object_exception_message");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let output = directory.join(format!("error-{backend:?}{}", std::env::consts::EXE_SUFFIX));
        compile_program(
            "object Problem { var message oftype string = \"useful failure details\" }\nvar problem = Problem()\nassert_eq(string(problem), \"<Problem>\")\nattempt { panic(problem) } catch caught oftype Problem { assert_eq(caught.message, \"useful failure details\") }\npanic(problem)\n",
            backend,
            &output,
        );
        run_compiled_binary_expect_failure(&output, "useful failure details");
    }
    remove_native_fixtures(&directory);
}

#[test]
fn selective_object_import_preserves_named_method_contracts() {
    let sandbox = temp_dir("fidan_selective_object_methods");
    // Keep native images under target: Windows scanners can retain exited images.
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/native-regressions")
        .join(sandbox.file_name().unwrap());
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("models.fdn"), r#"
object Registry {
    action label with (certain name oftype string, optional description oftype string = "default", optional aliases oftype list oftype string = []) returns string {
        assert_eq(description, "default")
        assert_eq(aliases, ["alias"])
        return name
    }
}
"#).unwrap();
    let source = r#"use models.{Registry}
var registry = Registry()
assert_eq(registry.label("entry", aliases = ["alias"]), "entry")
print("selective object methods passed")
"#;
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let output = directory.join(format!(
            "import-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program(source, backend, &output);
        run_compiled_binary_clean(&output, "selective object methods passed");
    }
    remove_native_fixtures(&sandbox);
}

#[path = "../../../test/diagnostics/runtime_cases.rs"]
mod runtime_diagnostic_cases;

#[test]
fn runtime_diagnostic_identity_across_aot_boundaries() {
    let directory = temp_dir("fidan_runtime_diagnostics");
    let fixtures = directory.join("fixtures");
    let cases = runtime_diagnostic_cases::cases(&fixtures);
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        for opt_level in [OptLevel::O0, OptLevel::O3] {
            for case in &cases {
                let binary = directory.join(format!(
                    "{}-{backend:?}-{opt_level:?}{}",
                    case.name,
                    std::env::consts::EXE_SUFFIX
                ));
                compile_program_with_settings(
                    &case.source,
                    backend,
                    &binary,
                    &AotTestSettings {
                        opt_level,
                        lto: if backend == Backend::Llvm {
                            LtoMode::Full
                        } else {
                            LtoMode::Off
                        },
                        ..AotTestSettings::default()
                    },
                );
                let result = Command::new(&binary)
                    .output()
                    .expect("execute diagnostic fixture");
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(
                    !result.status.success(),
                    "{}/{backend:?} unexpectedly succeeded",
                    case.name
                );
                assert_eq!(
                    result.status.code(),
                    Some(1),
                    "{}/{backend:?}: {stderr}",
                    case.name
                );
                runtime_diagnostic_cases::assert_code(&stderr, case.code);
                if case.name.ends_with("group") {
                    assert!(
                        stderr.contains("task one") && stderr.contains("task two"),
                        "{stderr}"
                    );
                }
                if case.name == "direct" {
                    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "before");
                }
                // Wrapping the same failure verifies catchability, not only formatting.
                let caught = case.caught_source();
                let caught_binary = binary.with_file_name(format!(
                    "caught-{}",
                    binary.file_name().unwrap().to_string_lossy()
                ));
                compile_program_with_settings(
                    &caught,
                    backend,
                    &caught_binary,
                    &AotTestSettings {
                        opt_level,
                        lto: if backend == Backend::Llvm {
                            LtoMode::Full
                        } else {
                            LtoMode::Off
                        },
                        ..AotTestSettings::default()
                    },
                );
                let result = Command::new(&caught_binary)
                    .output()
                    .expect("execute caught fixture");
                assert_eq!(
                    result.status.success(),
                    case.catchable,
                    "{}/{backend:?}: {}",
                    case.name,
                    String::from_utf8_lossy(&result.stderr)
                );
                if case.catchable {
                    assert_eq!(
                        String::from_utf8_lossy(&result.stdout)
                            .replace("\r\n", "\n")
                            .trim(),
                        case.caught_stdout(),
                        "{}/{backend:?}",
                        case.name
                    );
                    assert!(
                        result.stderr.is_empty(),
                        "{}",
                        String::from_utf8_lossy(&result.stderr)
                    );
                } else {
                    runtime_diagnostic_cases::assert_code(
                        &String::from_utf8_lossy(&result.stderr),
                        case.code,
                    );
                }
            }
        }
    }
    runtime_diagnostic_cases::cleanup(&fixtures);
    remove_native_fixtures(&directory);
}

#[test]
fn function_entry_guards_are_not_reentered_by_mir_backedges() {
    fn tail_loop(program: &mut fidan_mir::MirProgram) {
        let mut rewritten = 0;
        for function in &mut program.functions {
            for block in &mut function.blocks {
                let before = block.instructions.len();
                block.instructions.retain(|instruction| !matches!(instruction, fidan_mir::Instr::Call { callee: fidan_mir::Callee::Fn(id), .. } if *id == function.id));
                if block.instructions.len() != before {
                    rewritten += 1;
                    block.terminator = fidan_mir::Terminator::Goto(fidan_mir::BlockId(0));
                }
            }
        }
        assert_eq!(
            rewritten, 1,
            "fixture must retain a self-tail-call before the MIR loop rewrite"
        );
    }
    let directory = temp_dir("fidan_entry_guard_backedge");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            continue;
        }
        let binary = directory.join(format!(
            "backedge-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program_with_settings(
            "var counter = 0\naction spin { counter += 1; if counter < 2048 { spin() } }\nspin()\nassert_eq(counter, 2048)\nprint(\"entry guard passed\")",
            backend,
            &binary,
            &AotTestSettings {
                mir_transform: Some(tail_loop),
                lto: if backend == Backend::Llvm {
                    LtoMode::Full
                } else {
                    LtoMode::Off
                },
                ..AotTestSettings::default()
            },
        );
        run_compiled_binary_clean(&binary, "entry guard passed");
    }
    remove_native_fixtures(&directory);
}

#[test]
fn xor_precedence_and_errors_agree_across_aot_backends_and_optimization() {
    let directory = temp_dir("fidan_xor_precedence");
    for backend in [Backend::Cranelift, Backend::Llvm] {
        if backend == Backend::Llvm && !llvm_available() {
            eprintln!("SKIP LLVM XOR conformance: no compatible local helper");
            continue;
        }
        for opt_level in [
            OptLevel::O0,
            OptLevel::O1,
            OptLevel::O2,
            OptLevel::O3,
            OptLevel::Os,
            OptLevel::Oz,
        ] {
            let output = directory.join(format!(
                "xor-{backend:?}-{opt_level:?}{}",
                std::env::consts::EXE_SUFFIX
            ));
            compile_program_with_settings(
                include_str!("../../../test/examples/xor_precedence_regression.fdn"),
                backend,
                &output,
                &AotTestSettings {
                    opt_level,
                    lto: if backend == Backend::Llvm {
                        LtoMode::Full
                    } else {
                        LtoMode::Off
                    },
                    ..AotTestSettings::default()
                },
            );
            run_compiled_binary_clean(&output, "xor precedence passed");
        }
        let output = directory.join(format!(
            "invalid-xor-{backend:?}{}",
            std::env::consts::EXE_SUFFIX
        ));
        compile_program_with_settings(
            "var value oftype flexible = 1\nprint(true xor value)\n",
            backend,
            &output,
            &AotTestSettings {
                lto: if backend == Backend::Llvm {
                    LtoMode::Full
                } else {
                    LtoMode::Off
                },
                ..AotTestSettings::default()
            },
        );
        run_compiled_binary_expect_failure(&output, "R0001");
    }
    remove_native_fixtures(&directory);
}
