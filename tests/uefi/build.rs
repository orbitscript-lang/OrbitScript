fn main() {
    println!("cargo:rustc-link-arg-bins=/entry:uefi_std_entry");
    println!("cargo:rerun-if-changed=build.rs");
}
