//! Compiles the GLSL shaders to SPIR-V with glslc (or glslangValidator),
//! else uses the prebuilt SPIR-V in shaders/.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    #[allow(clippy::single_element_loop)]
    for name in ["compose.comp"] {
        let src = PathBuf::from("shaders").join(name);
        println!("cargo:rerun-if-changed={}", src.display());
        let dst = out.join(format!("{name}.spv"));
        let ok = Command::new("glslc")
            .args(["-O", "--target-env=vulkan1.2", "-o"])
            .arg(&dst)
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            || Command::new("glslangValidator")
                .args(["-V", "--target-env", "vulkan1.2", "-o"])
                .arg(&dst)
                .arg(&src)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        if !ok {
            // No shader compiler: use the SPIR-V kept next to the source
            // (regenerate it with glslc when the shader changes).
            let prebuilt = PathBuf::from("shaders").join(format!("{name}.spv"));
            println!("cargo:warning=no glslc or glslangValidator: using {}", prebuilt.display());
            std::fs::copy(&prebuilt, &dst).expect("prebuilt SPIR-V");
        }
    }
}
