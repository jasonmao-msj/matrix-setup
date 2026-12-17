// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // 若由上一版本静默在线升级重启拉起，必须在进入 tauri-plugin-single-instance 之前
    // 等待旧进程彻底释放单实例互斥体与 WebView2 文件句柄，杜绝新旧实例撞锁双退。
    matrix_setup_lib::update::wait_for_previous_instance_if_handoff();
    matrix_setup_lib::run();
}
