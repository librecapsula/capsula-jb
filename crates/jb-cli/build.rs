fn main() {
    println!("cargo:rerun-if-changed=capsula-jb.manifest");
    println!("cargo:rerun-if-changed=capsula-jb.rc");
    println!("cargo:rerun-if-changed=../../resources/icon/capsula-jb.ico");
    #[cfg(target_env = "msvc")]
    let _ = embed_resource::compile("capsula-jb.rc", embed_resource::NONE);
}
