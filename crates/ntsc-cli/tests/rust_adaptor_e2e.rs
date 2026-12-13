use std::path::{Path, PathBuf};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

#[test]
fn program_build_reuses_dependencies_and_compiles_only_requested_bridges() {
    let project = Fixture(std::env::temp_dir().join(format!("ntsc_reuse_{}", std::process::id())));
    let root = &project.0;
    for name in ["stable_api", "other_api"] {
        write(
            root,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='1.0.0'\nedition='2021'\n"),
        );
        write(
            root,
            &format!("{name}/src/lib.rs"),
            "pub fn first() -> i64 { 11 }\npub fn second() -> i64 { 22 }\n",
        );
    }
    let run = |extra: &str, source: &str| {
        write(
            root,
            "neutron.toml",
            &format!(
                "[package]\nentry='main.nt'\noutput='demo'\ncompiler='>=0.1.0'\n[experimental]\nrust_modules=true\n[rust-deps]\nstable_api={{path='stable_api'}}\n{extra}\n"
            ),
        );
        write(root, "main.nt", source);
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ntsc"))
            .arg("run")
            .env("NTSC_CARGO_HOME", root.join("cache"))
            .env("CARGO_TERM_COLOR", "never")
            .env("CARGO_NET_OFFLINE", "true")
            .current_dir(root)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        (
            String::from_utf8(output.stdout).unwrap(),
            stderr.into_owned(),
        )
    };
    let first = "use @stable_api\nfun main() { say(@stable_api.first()) }";
    let (out, log) = run("", first);
    assert!(out.trim_end().ends_with("11"));
    assert!(log.contains("Compiling stable_api "), "{log}");
    let bridge = root.join(".ntsc/.bundle/src/ntsc_bridge_stable_api.rs");
    let compiled = std::fs::read_to_string(&bridge).unwrap();
    assert!(compiled.contains("ntsc_adaptor_stable_api_first("));
    assert!(!compiled.contains("ntsc_adaptor_stable_api_second("));
    assert!(!compiled.contains("ntsc_adaptor_stable_api_first_async("));

    let (out, log) = run(
        "other_api={path='other_api'}",
        "use @stable_api\nuse @other_api\nfun main() { say(@stable_api.second() + @other_api.first()) }",
    );
    assert!(out.trim_end().ends_with("33"), "{out}");
    assert!(!log.contains("Compiling stable_api "), "{log}");
    assert!(log.contains("Compiling other_api "), "{log}");

    let (out, _) = run("", first);
    assert!(out.trim_end().ends_with("11"));
    let manifest = std::fs::read_to_string(root.join(".ntsc/.bundle/Cargo.toml")).unwrap();
    assert!(!manifest.contains("other_api"));
    let (_, log) = run("", first);
    assert!(!log.contains("Compiling ntsc-adaptor-"), "{log}");
}

#[test]
fn shared_layouts_and_borrowed_receivers_survive_cross_adaptor_calls() {
    let root =
        Fixture(std::env::temp_dir().join(format!("ntsc_shared_layouts_{}", std::process::id())));
    let registry = root.0.join("registry");
    write(
        &registry,
        "owner-1.0.0/Cargo.toml",
        "[package]\nname = \"owner\"\nversion = \"1.0.0\"\nedition = \"2021\"\n[features]\nwide = []\n",
    );
    write(
        &registry,
        "owner-1.0.0/src/lib.rs",
        r#"
        pub struct Builder {
            #[cfg(feature = "wide")]
            padding: [u64; 8],
            label: String,
        }
        impl Builder {
            pub fn new(label: String) -> Self {
                Self { #[cfg(feature = "wide")] padding: [123; 8], label }
            }
            pub fn append(&mut self, text: String) { self.label.push_str(&text); }
            pub fn label(&self) -> &str { &self.label }
            pub fn inspect(&self, other: Builder) -> String { format!("{}:{}", self.label, other.label) }
            pub fn fail(&mut self) { self.label.push('!'); panic!("fixture panic"); }
        }
    "#,
    );
    write(
        &registry,
        "consumer-1.0.0/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"1.0.0\"\nedition = \"2021\"\n[dependencies]\nowner = { version = \"1\", features = [\"wide\"] }\n",
    );
    write(
        &registry,
        "consumer-1.0.0/src/lib.rs",
        "pub fn attach(mut builder: owner::Builder) -> owner::Builder { builder.append(String::from(\" attached\")); builder }\n",
    );
    write(
        &root.0,
        "neutron.toml",
        "[rust-deps]\nowner = \"1\"\nconsumer = \"1\"\n",
    );
    write(
        &root.0,
        "ntsc.lock",
        "[[package]]\nname = \"owner\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"fixture\"\n[[package]]\nname = \"consumer\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"fixture\"\n",
    );
    let cache = ntsc_cargo::cache::CacheRoot::at(root.0.join("cache"));
    for name in ["owner", "consumer"] {
        ntsc_cargo::adaptor::emit_adaptor(&cache, &root.0, name, "1.0.0", &registry, None, None)
            .unwrap();
    }
    let artifacts =
        ntsc_cargo::build::build_adaptors_with_native_links(&cache, &root.0, false).unwrap();
    assert_eq!(artifacts.archives.len(), 1);
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    assert!(
        std::process::Command::new("cargo")
            .args(["build", "--offline", "-j", "2", "-p", "ntsc-runtime"])
            .current_dir(workspace)
            .status()
            .unwrap()
            .success()
    );
    ntsc_codegen::emit::set_rust_export_types(&root.0);
    let object = ntsc_codegen::compile_source(
        r#"
        use @owner
        use @consumer
        use sys
        async fun use_builder(int builder) {
            await async.sleep(50)
            say(@owner.Builder_label(builder))
        }
        fun spawn_worker() {
            var int worker = @owner.Builder_new("worker")
            go use_builder(worker)
        }
        fun main() -> int {
            var int builder = @owner.Builder_new("start")
            builder = @consumer.attach(builder)
            @owner.Builder_append(builder, " updated")
            say(@owner.Builder_inspect(builder, @owner.Builder_new("other")))
            try { @owner.Builder_fail(builder) } catch (err) { say("caught") }
            say(@owner.Builder_label(builder))
            spawn_worker()
            sys.sleep(200)
            return 0
        }
    "#,
        ntsc_codegen::host_triple(),
        "borrows",
        &root.0,
    )
    .unwrap();
    let binary = root.0.join("borrows");
    ntsc_codegen::link_binary_with_extras(
        &object,
        &workspace
            .join("target/debug")
            .join(ntsc_codegen::runtime_lib_name()),
        &artifacts.archives,
        &artifacts.native_link_args,
        &binary,
    )
    .unwrap();
    let output = std::process::Command::new(binary).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "start attached updated:other\ncaught\nstart attached updated!\nworker\n"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("memory leak detected"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cow_parameters_are_generated_without_a_wrapper_crate() {
    let root =
        Fixture(std::env::temp_dir().join(format!("ntsc_cow_adaptor_{}", std::process::id())));
    let registry = root.0.join("registry");
    write(
        &registry,
        "cow-api-1.0.0/Cargo.toml",
        "[package]\nname = \"cow-api\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &registry,
        "cow-api-1.0.0/src/lib.rs",
        r#"
        use std::borrow::Cow;

        pub fn text(value: Cow<'_, str>) -> Cow<'_, str> { value }
        pub fn bytes(value: Cow<'_, [u8]>) -> Cow<'_, [u8]> { value }
        "#,
    );
    write(&root.0, "neutron.toml", "[rust-deps]\ncow-api = \"1\"\n");
    write(
        &root.0,
        "ntsc.lock",
        "[[package]]\nname = \"cow-api\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"fixture\"\n",
    );

    let cache = ntsc_cargo::cache::CacheRoot::at(root.0.join("cache"));
    ntsc_cargo::adaptor::emit_adaptor(&cache, &root.0, "cow-api", "1.0.0", &registry, None, None)
        .unwrap();
    let artifacts =
        ntsc_cargo::build::build_adaptors_with_native_links(&cache, &root.0, false).unwrap();
    assert_eq!(artifacts.archives.len(), 1);

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    assert!(
        std::process::Command::new("cargo")
            .args(["build", "--offline", "-j", "2", "-p", "ntsc-runtime"])
            .current_dir(workspace)
            .status()
            .unwrap()
            .success()
    );
    ntsc_codegen::emit::set_rust_export_types(&root.0);
    let object = ntsc_codegen::compile_source(
        r#"
        use @cow_api
        fun main() -> int {
            say(@cow_api.text("hello"))
            say(@cow_api.bytes("bytes"))
            return 0
        }
        "#,
        ntsc_codegen::host_triple(),
        "cow_api",
        &root.0,
    )
    .unwrap();
    let binary = root.0.join("cow_api");
    ntsc_codegen::link_binary_with_extras(
        &object,
        &workspace
            .join("target/debug")
            .join(ntsc_codegen::runtime_lib_name()),
        &artifacts.archives,
        &artifacts.native_link_args,
        &binary,
    )
    .unwrap();
    let output = std::process::Command::new(binary).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello\nbytes\n");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("memory leak detected"));
}

#[test]
fn fixed_bytes_and_fluent_receivers_preserve_ownership_and_fail_closed() {
    let root =
        Fixture(std::env::temp_dir().join(format!("ntsc_boundary_adaptor_{}", std::process::id())));
    let registry = root.0.join("registry");
    write(
        &registry,
        "boundary-1.0.0/Cargo.toml",
        "[package]\nname = \"boundary\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &registry,
        "boundary-1.0.0/src/lib.rs",
        r#"
        use std::sync::atomic::{AtomicUsize, Ordering};
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        pub struct Builder { pub bytes: [u8; 4] }
        impl Builder {
            pub fn new(bytes: [u8; 4]) -> Self { Self { bytes } }
            pub fn update(&mut self, bytes: &[u8; 4]) -> &mut Self {
                self.bytes = *bytes;
                self
            }
            pub fn identity(&self) -> &Self { self }
            pub fn other(&self) -> &Self {
                static OTHER: Builder = Builder { bytes: [0; 4] };
                &OTHER
            }
            pub fn checksum(&self) -> i64 { self.bytes.iter().map(|byte| i64::from(*byte)).sum() }
            pub fn fail(&mut self) -> &mut Self { self.bytes[0] = b'X'; panic!("fixture panic"); }
        }
        impl Drop for Builder {
            fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); }
        }
        pub fn drops() -> i64 { DROPS.load(Ordering::SeqCst) as i64 }
        pub fn mutate(bytes: &mut [u8; 4]) { bytes[0] = b'9'; }
        pub fn empty(bytes: [u8; 0]) -> i64 { bytes.len() as i64 }
        pub fn append(output: &mut String) { output.push('!'); }
        pub fn uppercase(output: &mut str) { output.make_ascii_uppercase(); }
        pub fn optional_bytes() -> Option<[u8; 4]> { Some(*b"abcd") }
        pub fn result_bytes() -> Result<[u8; 4], ()> { Ok(*b"abcd") }
        pub type Duration = Builder;
        pub mod durations {
            use core::time::Duration;
            pub fn seconds(value: Duration) -> u64 { value.as_secs() }
        }
        extern crate alloc;
        impl alloc::borrow::Borrow<[u8]> for Builder {
            fn borrow(&self) -> &[u8] { &self.bytes }
        }
        pub struct Raw([u8]);
        impl Raw {
            pub fn len(&self) -> usize { self.0.len() }
        }
        "#,
    );
    write(&root.0, "neutron.toml", "[rust-deps]\nboundary = \"1\"\n");
    write(
        &root.0,
        "ntsc.lock",
        "[[package]]\nname = \"boundary\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"fixture\"\n",
    );
    let cache = ntsc_cargo::cache::CacheRoot::at(root.0.join("cache"));
    ntsc_cargo::adaptor::emit_adaptor(&cache, &root.0, "boundary", "1.0.0", &registry, None, None)
        .unwrap();
    let artifacts =
        ntsc_cargo::build::build_adaptors_with_native_links(&cache, &root.0, false).unwrap();
    assert_eq!(artifacts.archives.len(), 1);
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    assert!(
        std::process::Command::new("cargo")
            .args(["build", "--offline", "-j", "2", "-p", "ntsc-runtime"])
            .current_dir(workspace)
            .status()
            .unwrap()
            .success()
    );
    ntsc_codegen::emit::set_rust_export_types(&root.0);
    let object = ntsc_codegen::compile_source(
        r#"
        use @boundary
        use arrays
        fun exercise() {
            var int builder = @boundary.Builder_new("abcd")
            builder = @boundary.Builder_update(builder, "efgh")
            say(@boundary.Builder_checksum(builder))
            @boundary.Builder_update(builder, "ijkl")
            say(@boundary.Builder_checksum(builder))
            builder = builder.update("ijkl")
            builder.update("ijkl")
            {
                var int other = @boundary.Builder_other(builder)
                say(@boundary.Builder_checksum(other))
            }
            try { @boundary.Builder_update(builder, "x") } catch (err) { say("short rejected") }
            try { @boundary.Builder_new("abcde") } catch (err) { say("long rejected") }
            try { @boundary.Builder_checksum(0) } catch (err) { say("null rejected") }
            try { @boundary.Builder_fail(builder) } catch (err) { say("panic caught") }
            say(@boundary.Builder_checksum(builder))
            {
                var int alias = @boundary.Builder_identity(builder)
                say(@boundary.Builder_checksum(alias))
                try { @boundary.Builder_update(builder, "mnop") } catch (err) { say("alias rejected") }
            }
            builder = @boundary.Builder_update(builder, "mnop")
            say(@boundary.Builder_checksum(builder))
            @boundary.Builder_set_bytes(builder, "qrst")
            say(@boundary.Builder_bytes(builder))
            var array[int] borrowed = @boundary.Builder_borrow(builder)
            say("" + arrays.length(borrowed))
            say("" + borrowed[0])
            @boundary.Builder_borrow(builder)
            builder.borrow()
            say("" + arrays.length(builder.borrow()))
            var string bytes = "1234"
            @boundary.mutate(bytes)
            say(bytes)
            say(@boundary.empty(""))
            var string text = "hello"
            @boundary.append(text)
            say(text)
            @boundary.uppercase(text)
            say(text)
            say(@boundary.seconds(2500))
        }
        fun main() -> int {
            exercise()
            say(@boundary.drops())
            return 0
        }
        "#,
        ntsc_codegen::host_triple(),
        "boundary",
        &root.0,
    )
    .unwrap();
    let binary = root.0.join("boundary");
    ntsc_codegen::link_binary_with_extras(
        &object,
        &workspace
            .join("target/debug")
            .join(ntsc_codegen::runtime_lib_name()),
        &artifacts.archives,
        &artifacts.native_link_args,
        &binary,
    )
    .unwrap();
    let output = std::process::Command::new(binary).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "410\n426\n0\nshort rejected\nlong rejected\nnull rejected\npanic caught\n409\n409\nalias rejected\n442\nqrst\n4\n113\n4\n9234\n0\nhello!\nHELLO!\n2\n1\n"
    );
    assert!(!stderr.contains("memory leak detected"), "{stderr}");
}

#[test]
fn scalar_bridges_work_from_neutron_in_direct_and_awaited_calls() {
    let project =
        Fixture(std::env::temp_dir().join(format!("ntsc_scalar_bridge_{}", std::process::id())));
    write(
        &project.0,
        "api/Cargo.toml",
        "[package]\nname = \"scalar_api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &project.0,
        "api/src/lib.rs",
        r#"
        mod generated { include!(concat!(env!("OUT_DIR"), "/api.rs")); }
        pub use generated::generated_value;
        mod constants {
            pub const ITEM: super::Item = super::Item(42);
        }
        pub use constants::ITEM as EXAMPLE;
        pub struct Item(i64);
        pub fn select<A, B>(_: A, first: B, _: A) -> B { first }
        pub fn apply(n: i64, f: &dyn Fn(i64) -> i64) -> i64 { f(f(n)) }
        pub fn on_worker(f: impl Fn(i64, i64) -> i64 + Send + Sync) -> i64 { f(20, 22) }
        impl Item { pub fn apply(&self, f: &mut dyn FnMut(i64) -> i64) -> i64 { f(self.0) } }
        pub fn second<T>(_: T, b: T) -> T { b }
        impl Item { pub fn identity<T>(&self, input: T) -> T { input } }
        use std::fmt;
        impl fmt::Display for Item {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "item {}", self.0) }
        }
        impl fmt::LowerHex for Item {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:x}", self.0) }
        }
        pub const VERSION: (u8,u8,u8) = (1,7,9);
        pub const HUGE: u128 = u128::MAX;
        pub fn wide_tuple() -> (i128,i128) { (0, i128::MIN) }
        pub fn write_text<W: fmt::Write>(out: &mut W) -> fmt::Result { out.write_str(" text") }
        pub fn write_bytes(out: &mut dyn std::io::Write) -> std::io::Result<()> { out.write_all(b" bytes") }
        pub fn fails(_: &mut impl fmt::Write) -> fmt::Result { Err(fmt::Error) }
        pub fn display(value: &str) -> impl fmt::Display + '_ { value }
        pub struct View<'a>(&'a str);
        impl<'a> fmt::Display for View<'a> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.0) }
        }
        pub fn view(value: &str) -> View<'_> { View(value) }
        pub fn unicode(c: char) -> char { c }
        pub fn count(fail: bool) -> Result<i64, ()> { if fail { Err(()) } else { Ok(-42) } }
        pub fn fraction() -> Result<f32, ()> { Ok(-1.25) }
        pub fn enabled() -> Result<bool, ()> { Ok(true) }
        pub fn wide() -> Result<u128, ()> { Ok(u128::MAX) }
    "#,
    );
    write(
        &project.0,
        "api/build.rs",
        r##"
        fn main() {
            println!("cargo:rerun-if-env-changed=NTSC_FIXTURE_VALUE");
            println!("cargo:rustc-cfg=has_generated_value");
            let n = std::env::var("NTSC_FIXTURE_VALUE").unwrap().parse::<i64>().unwrap();
            std::fs::write(std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("api.rs"),
                format!("#[cfg(has_generated_value)] pub fn generated_value() -> i64 {{ {n} }}")).unwrap();
        }
    "##,
    );
    write(
        &project.0,
        "neutron.toml",
        r#"
        [package]
        entry = "main.nt"
        output = "scalar-demo"
        compiler = ">=0.1.0"
        [experimental]
        rust_modules = true
        [rust-deps.scalar_api]
        path = "api"
    "#,
    );
    let run_with = |source: &str, n: &str| {
        write(&project.0, "main.nt", source);
        std::process::Command::new(env!("CARGO_BIN_EXE_ntsc"))
            .arg("run")
            .env("NTSC_FIXTURE_VALUE", n)
            .current_dir(&project.0)
            .env("NTSC_CARGO_HOME", project.0.join("cache"))
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap()
    };
    let run = |source| run_with(source, "17");
    let output = run(r#"
        use @scalar_api
        fun formatting() {
            var item = @scalar_api.EXAMPLE()
            var array[int] version = @scalar_api.VERSION()
            say("" + version[1])
            say(@scalar_api.apply(5, fun(int n) -> int { return n * 2 }))
            say(item.apply(fun(int n) -> int { return n - 10 }))
            say(@scalar_api.select("ignored", 31, "ignored"))
            say(@scalar_api.second(77, -12))
            if (@scalar_api.second_with_bool(false, true)) { say("generic bool") }
            say(item.identity("generic string"))
            say(@scalar_api.Item_identity_with_float(item, -1.5))
            say(@scalar_api.Item_fmt(item))
            say(@scalar_api.Item_fmt_lower_hex(item))
            var string output = "start"
            @scalar_api.write_text(output)
            @scalar_api.write_bytes(output)
            say(@scalar_api.view(output))
            say(@scalar_api.display("rendered"))
            try { @scalar_api.fails(output) } catch (err) { say("write error") }
            try { @scalar_api.wide_tuple() } catch (err) { say("tuple overflow") }
            try { @scalar_api.HUGE() } catch (err) { say("constant overflow") }
        }
        async fun main() -> int {
            say(@scalar_api.generated_value())
            formatting()
            var int item = @scalar_api.EXAMPLE()
            var int shared_item = item
            say(@scalar_api.Item_fmt(shared_item))
            var int async_item = await @scalar_api.EXAMPLE_async()
            say(@scalar_api.Item_fmt(async_item))
            var int x = -9
            var int delta = 1
            var int worker_sum = await @scalar_api.on_worker_async(fun(int a, int b) -> int { return a + b + delta })
            say("" + worker_sum)
            var int inferred = await @scalar_api.second_async(5, x)
            say("" + inferred)
            say(@scalar_api.unicode(128578))
            try { @scalar_api.unicode(55296) } catch (err) { say("invalid scalar") }
            try { @scalar_api.unicode(4294967361) } catch (err) { say("out of range") }
            say(@scalar_api.count(false) + 1)
            say(@scalar_api.fraction() * 2.0)
            if (@scalar_api.enabled()) { say("enabled") }
            try { @scalar_api.count(true) } catch (err) { say("error") }
            try { @scalar_api.wide() } catch (err) { say("overflow") }
            var int n = await @scalar_api.count_async(false)
            var float f = await @scalar_api.fraction_async()
            var bool b = await @scalar_api.enabled_async()
            if (n == -42) { say("async integer") }
            if (f == -1.25) { say("async float") }
            if (b) { say("async enabled") }
            return 0
        }
    "#);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(stdout.ends_with("17\n7\n20\n32\n31\n-12\ngeneric bool\ngeneric string\n-1.5\nitem 42\n2a\nstart text bytes\nrendered\nwrite error\ntuple overflow\nconstant overflow\nitem 42\nitem 42\n43\n-9\n128578\ninvalid scalar\nout of range\n-41\n-2.5\nenabled\nerror\noverflow\nasync integer\nasync float\nasync enabled\n"), "{stdout}");
    assert!(!stderr.contains("memory leak detected"), "{stderr}");

    let refreshed = run_with(
        r#"use @scalar_api
        fun main() { say(@scalar_api.generated_value()) }
    "#,
        "23",
    );
    assert!(
        refreshed.status.success(),
        "{}",
        String::from_utf8_lossy(&refreshed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&refreshed.stdout)
            .trim_end()
            .ends_with("23")
    );

    let invalid_callback = run(r#"
        use @scalar_api
        fun main() { say(@scalar_api.apply(5, 1)) }
    "#);
    assert!(
        !invalid_callback.status.success()
            && String::from_utf8_lossy(&invalid_callback.stderr)
                .contains("requires a Neutron lambda")
    );

    let mismatch = run(r#"
        use @scalar_api
        fun main() { say(@scalar_api.second(1, "wrong")) }
    "#);
    let stderr = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        !mismatch.status.success() && stderr.contains("cannot infer Rust generic arguments"),
        "{stderr}"
    );

    let failed = run(r#"
        use @scalar_api
        async fun main() -> int {
            var int value = await @scalar_api.count_async(true)
            return value
        }
    "#);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        !failed.status.success() && stderr.contains("returned Err"),
        "{stderr}"
    );
}

#[test]
#[ignore = "requires a nightly Rust toolchain selected for the fixture"]
fn compiler_discovery_runs_derived_and_macro_generated_apis() {
    let fixture =
        Fixture(std::env::temp_dir().join(format!("ntsc_derived_api_{}", std::process::id())));
    write(
        &fixture.0,
        "neutron.toml",
        r#"
        [package]
        entry = "main.nt"
        output = "derived"
        compiler = ">=0.1.0"
        [experimental]
        rust_modules = true
        rust_compiler_discovery = true
        [rust-deps.derived_api]
        path = "api"
    "#,
    );
    write(
        &fixture.0,
        "macros/Cargo.toml",
        "[package]\nname='test_macros'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n",
    );
    write(
        &fixture.0,
        "macros/src/lib.rs",
        r#"
        extern crate proc_macro;
        #[proc_macro_derive(Answer)]
        pub fn answer(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
            "impl Item { pub fn answer() -> i64 { 42 } }".parse().unwrap()
        }
    "#,
    );
    write(
        &fixture.0,
        "api/Cargo.toml",
        "[package]\nname='derived_api'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ntest_macros={path='../macros'}\n",
    );
    write(
        &fixture.0,
        "api/src/lib.rs",
        r#"
        #[derive(test_macros::Answer)] pub struct Item;
        macro_rules! define { ($($id:ident => $v:expr),*) => { $(pub fn $id() -> i64 { $v })* }; }
        define!(first => 7, second => 13);
    "#,
    );
    write(
        &fixture.0,
        "main.nt",
        r#"
        use @derived_api
        fun main() {
            say(@derived_api.Item.answer())
            say(@derived_api.first())
            say(@derived_api.second())
        }
    "#,
    );
    for _ in 0..2 {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ntsc"))
            .arg("run")
            .current_dir(&fixture.0)
            .env("CARGO_NET_OFFLINE", "true")
            .env("NTSC_CARGO_HOME", fixture.0.join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .replace("\r\n", "\n")
                .ends_with("42\n7\n13\n")
        );
    }
}

#[test]
fn scoped_rust_expressions_and_sessions_run_through_the_cli() {
    let project =
        Fixture(std::env::temp_dir().join(format!("ntsc_rust_expressions_{}", std::process::id())));
    write(
        &project.0,
        "api/Cargo.toml",
        "[package]\nname='scope-api'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &project.0,
        "api/src/lib.rs",
        r#"
        #[macro_export]
        macro_rules! repeat { ($x:expr; $n:expr) => { ($x).repeat($n) }; }
        #[macro_export]
        macro_rules! keyed { ([total => $n:expr], @twice) => { $n + $n }; }
        pub fn size<const N: usize>() -> i64 { N as i64 }
        #[macro_export]
        macro_rules! label { ($fmt:literal, $value:expr) => { format!($fmt, $value) }; }
        pub unsafe fn promised(n: i64) -> i64 { n + 1 }
        pub unsafe fn first(values: &[i64]) -> i64 { *values.get_unchecked(0) }
        pub fn twice(n: i64, f: &mut dyn FnMut(i64) -> i64) -> i64 { f(n) + f(n) }
        pub fn smaller<T>(a: T, b: T) -> T where T: Ord + Copy { if a < b { a } else { b } }
        pub fn mixed<F>(callback: F) -> String where F: FnOnce(&str, f32, bool) -> String {
            callback("mix", 1.5, true)
        }
        type Stored = Box<dyn Fn(i64, i64) -> i64 + Send + Sync>;
        static SAVED: std::sync::Mutex<Option<Stored>> = std::sync::Mutex::new(None);
        pub fn save(f: Box<dyn Fn(i64, i64) -> i64 + Send + Sync>) { *SAVED.lock().unwrap() = Some(f); }
        pub fn fire() -> i64 {
            let f = SAVED.lock().unwrap().take().unwrap();
            std::thread::spawn(move || f(12, 3)).join().unwrap()
        }
        pub fn signal(callback: impl Fn()) { callback() }
        pub fn bit(callback: &dyn Fn(i32, i32) -> bool) -> bool { callback(2, 3) }
        pub fn scale(callback: &mut dyn FnMut(f64) -> f32) -> f32 { callback(1.25) }
        pub struct Page(i64);
        impl Page {
            pub fn number(&self) -> i64 { self.0 }
            pub fn set(&mut self, number: i64) { self.0 = number; }
        }
        pub struct Counter(std::cell::Cell<i64>);
        impl Counter {
            pub fn new() -> Self { Self(std::cell::Cell::new(8)) }
            pub fn identity(&self) -> &Self { self }
            pub fn read(&self) -> i64 { self.0.get() }
        }
        pub struct Node(i64, Option<Box<Node>>);
        impl Node {
            pub fn tree() -> Self { Self(1, Some(Box::new(Self(2, None)))) }
            pub fn child(&self) -> &Self { self.1.as_deref().unwrap_or(self) }
            pub fn number(&self) -> i64 { self.0 }
        }
        pub struct Document(Page);
        impl Document {
            pub fn new() -> Self { Self(Page(7)) }
            pub fn page(&self) -> &Page { &self.0 }
            pub fn edit(&mut self) -> &mut Page { &mut self.0 }
            pub fn lookup(&self, yes: bool) -> Option<&Page> { yes.then_some(&self.0) }
            pub fn checked(&self) -> Result<&Page, ()> { Ok(&self.0) }
        }
        pub fn choose<'a>(right: bool, a: &'a Document, b: &'a Document) -> &'a Page {
            if right { &b.0 } else { &a.0 }
        }
        pub fn first_page(doc: &Document) -> &Page { &doc.0 }
        pub struct Book(String);
        static DROPS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        impl Drop for Book { fn drop(&mut self) { DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst); } }
        pub fn drops() -> i64 { DROPS.load(std::sync::atomic::Ordering::SeqCst) }
        impl Book {
            pub fn new(text: String) -> Self { Self(text) }
            pub fn name(&self) -> &str { &self.0 }
        }
        pub struct Reader<'a>(pub std::str::Bytes<'a>);
        pub fn read(s: &str) -> Reader<'_> { Reader(s.bytes()) }
    "#,
    );
    write(
        &project.0,
        "neutron.toml",
        "[package]\nentry='main.nt'\noutput='scope'\ncompiler='>=0.1.0'\n[experimental]\nrust_modules=true\n[rust-deps.scope-api]\npath='api'\n",
    );
    let run = |source: &str| {
        write(&project.0, "main.nt", source);
        std::process::Command::new(env!("CARGO_BIN_EXE_ntsc"))
            .arg("run")
            .current_dir(&project.0)
            .env("NTSC_CARGO_HOME", project.0.join("cache"))
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap()
    };
    let program = r##"
        use @scope_api as api
        fun visits_input() -> int { say("once"); return 3 }
        fun product(int a, int b) -> int { return a * b }
        fun remember() {
            var string prefix = "saved"
            var int bias = 5
            @api.save(fun(int a, int b) -> int { say(prefix); return a + b + bias })
            bias = 99
        }
        fun width_of() -> int { return @api.size::<{ 1 << 9 }>() }
        fun main() {
            var int width = width_of()
            var string title = @api.label!("size {}", 513)
            say("" + width)
            say(title)
            @api.label!("discard {}", 0)
            var string repeated = @api.repeat!["xy"; 2]
            say(repeated)
            var int key = @api.keyed!(tokens: r"[total => arg0], @twice", visits_input())
            say("" + key)
            var int visits = 0
            @api.signal(fun() { visits = visits + 1 })
            say("" + visits)
            @api.signal(fun() {})
            @api.save(product)
            say(@api.fire())
            remember()
            say(@api.fire())
            var string suffix = "!"
            say(@api.mixed(fun(string text, float f, bool yes) -> string {
                if (yes && f > 1.0) { return text + suffix }
                return text
            }))
            if (@api.bit(fun(int a, int b) -> bool { return a < b })) { say("ordered") }
            var float gain = 2.0
            if (@api.scale(fun(float v) -> float { return v * gain }) == 2.5) { say("scaled") }
            var doc = @api.Document_new()
            {
                var editor = doc.edit()
                editor.set(9)
            }
            var page = doc.page()
            say(page.number())
            var found = doc.lookup(true)
            say(found.number())
            var checked = doc.checked()
            say(checked.number())
            var first = @api.first_page(doc)
            say(first.number())
            var counter = @api.Counter_new()
            var same = @api.Counter_identity(counter)
            say(@api.Counter_read(same))
            var tree = @api.Node_tree()
            var branch = @api.Node_child(tree)
            say(@api.Node_number(branch))
            var other = @api.Document_new()
            var chosen = @api.choose(true, doc, other)
            say(chosen.number())
            var duplicated = @api.choose(false, doc, doc)
            say(duplicated.number())
            say(@api.smaller(23, 17))
            unsafe { say("" + @api.promised(41) as int) }
            var array[int] raw = @api!(bytes, r"vec![255, 0]")
            say("" + @api!(int, r"i64::from(arg0[0])", raw))
            say(@api!(string, r#"{ let suffix = |s: String| dep::repeat!(s; 2) + "!"; suffix(arg0) }"#, "ab"))
            var int total = 1
            var string word = "callback"
            say(@api.twice(2, fun(int n) -> int { total = total + n; say(word); return total }))
            say("" + total)
            var book = @api.Book_new("owned")
            say(@api!(string, r"arg0.name().to_owned()", book))
            var pages = @api!(session, r"{ let s = arg0.name(); session.yield_value(s.len() as i64).await; i64::from(s.as_bytes()[0]) }", take: book)
            say(pages.resume(0))
            say(pages.resume(0))
            {
                var unfinished = @api!(session, r#"{ let book = dep::Book::new("held".into()); session.yield_value(9).await; book.name().len() as i64 }"#)
                unfinished.resume(0)
            }
            say(@api.drops())
            var stream = @api!(session, r#"{
                let mut reader = dep::read(&arg0);
                let a = reader.0.next().unwrap();
                let b = session.yield_value(i64::from(a)).await;
                i64::from(reader.0.next().unwrap()) + b
            }"#, "AB")
            say(stream.resume(0))
            say(stream.resume(2))
            if (stream.done()) { say("done") }
            try { stream.resume(0) } catch (err) { say("closed") }
            unsafe { say("" + @api!(int, r"unsafe { dep::first(&[arg0]) }", 42)) }
        }
    "##;
    for shift in [9, 8] {
        let output = run(&program.replace("1 << 9", &format!("1 << {shift}")));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.ends_with(&format!(
                "{}\nsize 513\nxyxy\nonce\n6\n1\n36\nsaved\n20\nmix!\nordered\nscaled\n9\n9\n9\n9\n8\n2\n7\n9\n17\n42\n255\nabab!\ncallback\ncallback\n8\n5\nowned\n5\n111\n2\n65\n68\ndone\nclosed\n42\n",
                1 << shift
            )),
            "{stdout}"
        );
        assert!(!stderr.contains("memory leak detected"), "{stderr}");
    }
    for (source, diagnostic) in [
        ("var x = @scope_api.size::<3>()", "use a typed binding"),
        (
            "var int x = 1 + @scope_api.size::<3>()",
            "use a typed binding",
        ),
        (
            "@scope_api.bit(fun(int a) -> bool { return true })",
            "requires a Neutron lambda",
        ),
        (
            r#"say("" + @scope_api.promised(1) as int)"#,
            "requires unsafe",
        ),
        (
            r#"say("" + @scope_api!(int, r"unsafe { dep::first(&[5]) }"))"#,
            "usage of an `unsafe` block",
        ),
        (
            r##"say("" + @scope_api!(int, r#"{ let _: &'static str = &arg0; 1 }"#, "local"))"##,
            "does not live long enough",
        ),
    ] {
        let denied = run(&format!("use @scope_api\nfun main() {{ {source} }}"));
        let stderr = String::from_utf8_lossy(&denied.stderr);
        assert!(
            !denied.status.success() && stderr.contains(diagnostic),
            "{stderr}"
        );
    }
}
