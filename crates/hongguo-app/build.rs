use std::fs;
use std::path::PathBuf;

/// 将 vendor/ffmpeg 下的动态库复制到可执行文件同级的 ffmpeg/ 目录，
/// 以便成品目录自包含（运行期优先加载 exe 旁 ffmpeg/，回退 vendor 目录）。
fn copy_ffmpeg_runtime() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let vendor = manifest.join("..").join("..").join("vendor").join("ffmpeg");
    let vendor = match vendor.canonicalize() {
        Ok(p) => p,
        Err(_) => return,
    };
    println!("cargo:rerun-if-changed={}", vendor.display());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    // OUT_DIR = <target>/<profile>/build/<pkg>-<hash>/out → profile 目录向上第 3 层
    let profile_dir = match out_dir.ancestors().nth(3) {
        Some(p) => p.to_path_buf(),
        None => return,
    };
    let dest = profile_dir.join("ffmpeg");
    if fs::create_dir_all(&dest).is_err() {
        return;
    }
    let entries = match fs::read_dir(&vendor) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("dll")) != Some(true) {
            continue;
        }
        let name = match path.file_name() {
            Some(n) => n.to_os_string(),
            None => continue,
        };
        let target = dest.join(&name);
        let need = match (fs::metadata(&path), fs::metadata(&target)) {
            (Ok(src), Ok(dst)) => dst.len() != src.len(),
            (Ok(_), Err(_)) => true,
            _ => false,
        };
        if need {
            let _ = fs::copy(&path, &target);
        }
    }
}

fn main() {
    slint_build::compile("ui/app.slint").expect("failed to compile Slint UI");
    copy_ffmpeg_runtime();
}
