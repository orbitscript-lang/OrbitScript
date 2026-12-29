//! A UEFI program that embeds OrbitScript: it asks a script how to boot, as
//! a boot manager with a scripted configuration would, and then checks what
//! differs from other systems underneath. `run.sh` boots it and looks for
//! its last line.

use std::cell::RefCell;
use std::rc::Rc;

use orbit::{Chunk, Config, Error, Isolate, Runtime, Table};

/// The configuration, on the disk the program was started from.
const CONFIG: &str = "\\config.orb";

fn main() {
    uefi_std_entry::link();
    // A panic can't be caught on UEFI. Shut down after its message, so that a
    // failed test ends at once.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        shut_down();
    }));
    println!("booted {}", uefi::system::firmware_vendor());

    configuration();
    print_goes_where_the_host_says();
    libraries();
    the_heap_grows_and_shrinks();
    running_out_of_memory_is_an_error();
    deep_calls_are_an_error();
    deeply_nested_source_compiles();

    println!("orbit-uefi: passed");
    shut_down();
}

fn shut_down() {
    uefi::runtime::reset(
        uefi::runtime::ResetType::SHUTDOWN,
        uefi::Status::SUCCESS,
        None,
    );
}

/// An isolate as a UEFI program should make one.
fn isolate() -> Isolate {
    // The firmware promises a program 128 KiB of stack.
    let mut config = Config::default().native_stack_limit(64 << 10);
    // `run.sh` gives this machine no random numbers, and `std` panics when
    // asked for some, so the host has to choose the seed.
    if cfg!(target_arch = "aarch64") {
        config = config.fixed_hash_seed(7);
    }
    let mut iso = Runtime::new().new_isolate(config);
    orbit_std::install(&mut iso, &orbit_std::Options::default()).expect("the libraries install");
    iso
}

fn exec(iso: &mut Isolate, src: &str) {
    iso.exec(Chunk::new(src).name("=test"))
        .unwrap_or_else(|e| panic!("{e}"));
}

fn configuration() {
    let source = std::fs::read(CONFIG).expect("the configuration is on the disk");
    let memory = uefi::boot::memory_map(uefi::boot::MemoryType::LOADER_DATA)
        .map(|map| {
            use uefi::mem::memory_map::MemoryMap;
            let pages: u64 = map
                .entries()
                .filter(|d| d.ty == uefi::boot::MemoryType::CONVENTIONAL)
                .map(|d| d.page_count)
                .sum();
            pages * 4096 / (1 << 20)
        })
        .expect("the firmware gives its memory map");
    let vendor = uefi::system::firmware_vendor().to_string();

    let logged = Rc::new(RefCell::new(Vec::<String>::new()));
    let log = logged.clone();
    let mut iso = isolate();
    let (title, options) = iso
        .scope(|s| {
            let machine = s.create_table();
            machine.set("arch", std::env::consts::ARCH)?;
            machine.set("memory_mib", memory as i64)?;
            machine.set("vendor", vendor.as_str())?;
            s.globals().set("machine", machine)?;
            s.globals().set(
                "log",
                s.create_function(move |c| {
                    log.borrow_mut().push(c.check::<String>(0)?);
                    c.ret(())
                }),
            )?;
            let name = format!("@{CONFIG}");
            let exports: Table = s.load(Chunk::new(&source).name(&name))?.call(())?[0].get()?;
            let choose: orbit::Function = exports.get("choose")?;
            let entry: Table = choose.call(())?[0].get()?;
            let options: Table = entry.get("options")?;
            let first: String = options.get(1)?;
            Ok::<_, Error>((entry.get::<String>("title")?, first))
        })
        .unwrap_or_else(|e| panic!("{e}"));
    println!("the script chose \"{title}\" with {options}");
    assert_eq!(title, format!("Linux on {vendor}"));
    assert!(options.starts_with("console="));
    assert_eq!(logged.borrow().len(), usize::from(memory < 512));
}

#[derive(Debug, Clone, Default)]
struct Output(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn print_goes_where_the_host_says() {
    let out = Output::default();
    let mut iso = isolate();
    exec(&mut iso, "print('on the console')");
    iso.set_stdout(out.clone());
    exec(&mut iso, "print('in the host', 1)");
    assert_eq!(*out.0.borrow(), b"in the host\t1\n");
}

fn libraries() {
    let mut iso = isolate();
    exec(
        &mut iso,
        r#"
        assert(io == nil and os == nil)
        assert(string.format("%.3f %5d|%s", 1 / 3, 42, "x") == "0.333    42|x")
        assert(1e15 + 0.5 == 1000000000000000.5 and math.sin(0) == 0.0)
        assert(math.type(2 ^ 53) == "float" and 7 // -2 == -4)
        local a, b = math.random(1 << 60), math.random(1 << 60)
        assert(a ~= b)
        math.randomseed(7)
        local x = math.random(1000)
        math.randomseed(7)
        assert(x == math.random(1000))
        local json = require("std.json")
        assert(json.decode('{"a": [1, 2.5]}').a[2] == 2.5)
        local f, e = loadfile("\\missing.lua")
        assert(not f and e:find("cannot open"), e)
        local f = assert(loadfile("\\config.orb"))
        assert(load(string.dump(function() return 3 end))() == 3)
        local ok, e = pcall(error, { code = 5 })
        assert(not ok and e.code == 5)
        assert(coroutine.wrap(function(n) return n + 1 end)(4) == 5)
        "#,
    );
}

/// Every arena starts small and moves to a larger allocation as it fills.
fn the_heap_grows_and_shrinks() {
    let mut iso = isolate();
    exec(
        &mut iso,
        r#"
        local function build(n)
          local list = {}
          for i = 1, n do
            list[i] = { i, name = "item " .. i, f = function() return i end }
          end
          return list
        end
        for _ = 1, 3 do
          local list = build(50000)
          for i = 1, #list do
            local v = list[i]
            assert(v[1] == i and v.name == "item " .. i and v.f() == i)
          end
          local full = collectgarbage("count")
          list = nil
          collectgarbage()
          assert(collectgarbage("count") < full / 4)
        end
        "#,
    );
}

fn running_out_of_memory_is_an_error() {
    let mut iso = isolate();
    iso.gc().set_limit(Some(8 << 20));
    exec(
        &mut iso,
        r#"
        local ok, e = pcall(function()
          local list = {}
          for i = 1, math.huge do list[i] = { i } end
        end)
        assert(not ok and tostring(e):find("not enough memory"), e)
        collectgarbage()
        assert(#("x"):rep(1000) == 1000)
        "#,
    );
}

fn deep_calls_are_an_error() {
    let mut iso = isolate();
    exec(
        &mut iso,
        r#"
        local levels = 0
        local function f()
          levels = levels + 1
          return (string.gsub("x", "x", f))
        end
        local ok, e = pcall(f)
        assert(not ok and tostring(e):find("C stack overflow"), e)
        assert(levels > 10, levels)
        "#,
    );
}

/// Compiling keeps its work on the heap, so source may nest far deeper than
/// the firmware's stack would allow.
fn deeply_nested_source_compiles() {
    let mut iso = isolate();
    exec(
        &mut iso,
        r#"
        local n = 40
        local function nest(open, middle, close, name)
          assert(load(open:rep(n) .. middle .. close:rep(n), name))
        end
        nest("local function f() ", "", "end ", "=lua")
        nest("if x then ", "", "end ", "=lua")
        nest("fn f() {", "", "}", "@nest.orb")
        nest("match 1 { _ => ", "1", "}", "@nest.orb")
        "#,
    );
}
