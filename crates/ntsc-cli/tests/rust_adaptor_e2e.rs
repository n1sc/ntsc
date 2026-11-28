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
            try { @boundary.Builder_other(builder) } catch (err) { say("other rejected") }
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
        "410\n426\nother rejected\nshort rejected\nlong rejected\nnull rejected\npanic caught\n409\n409\nalias rejected\n442\nqrst\n4\n113\n4\n9234\n0\nhello!\nHELLO!\n2\n1\n"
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
        mod constants {
            pub const ITEM: super::Item = super::Item(42);
        }
        pub use constants::ITEM as EXAMPLE;
        pub struct Item(i64);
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
    let output = run(r#"
        use @scalar_api
        fun formatting() {
            var item = @scalar_api.EXAMPLE()
            var array[int] version = @scalar_api.VERSION()
            say("" + version[1])
            say(@scalar_api.second_with_int(77, -12))
            if (@scalar_api.second_with_bool(false, true)) { say("generic bool") }
            say(@scalar_api.Item_identity_with_string(item, "generic string"))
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
            formatting()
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
    assert!(stdout.ends_with("7\n-12\ngeneric bool\ngeneric string\n-1.5\nitem 42\n2a\nstart text bytes\nrendered\nwrite error\ntuple overflow\nconstant overflow\n128578\ninvalid scalar\nout of range\n-41\n-2.5\nenabled\nerror\noverflow\nasync integer\nasync float\nasync enabled\n"), "{stdout}");
    assert!(!stderr.contains("memory leak detected"), "{stderr}");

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
