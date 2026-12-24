fn main() {
    slint_build::compile("ui/app.slint").expect("编译 Slint 界面失败");

    // 给 Windows 的 exe 加上图标和版本信息，需要在 Windows 上编译
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/icon.ico");
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "CuePuff")
            .set("FileDescription", "CuePuff")
            .compile()
            .expect("写入程序图标失败");
    }
}
