use crate::{avx2_available, BackendMeasurement, ZenzaiModel, AVX2_DIR};
use std::{env, path::Path, time::Duration};
use tokio::{process::Command, time::timeout};
use windows::{
    core::Interface,
    Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    },
};

pub fn vulkan_available() -> bool {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .any(|dir| !dir.as_os_str().is_empty() && dir.join("vulkan-1.dll").is_file())
}

fn cpu_name() -> String {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::__cpuid;
        if __cpuid(0x80000000).eax >= 0x80000004 {
            let mut brand = [0u8; 48];
            for (leaf, chunk) in (0x80000002..=0x80000004).zip(brand.chunks_exact_mut(16)) {
                let r = __cpuid(leaf);
                for (dst, word) in chunk.chunks_exact_mut(4).zip([r.eax, r.ebx, r.ecx, r.edx]) {
                    dst.copy_from_slice(&word.to_le_bytes());
                }
            }
            return String::from_utf8_lossy(&brand)
                .trim_matches('\0')
                .trim()
                .to_owned();
        }
    }
    env::var("PROCESSOR_IDENTIFIER").unwrap_or_default()
}

pub fn hardware(base: &Path, vulkan: bool) -> String {
    let cpu = cpu_name();
    let mut adapters = Vec::new();
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut index = 0;
            while let Ok(adapter) = factory.EnumAdapters1(index) {
                index += 1;
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let driver = adapter
                    .CheckInterfaceSupport(&IDXGIDevice::IID)
                    .unwrap_or_default();
                adapters.push((
                    desc.VendorId,
                    desc.DeviceId,
                    desc.SubSysId,
                    desc.Revision,
                    desc.DedicatedVideoMemory,
                    driver,
                ));
            }
        }
    }
    adapters.sort_unstable();
    let threads = env::var("NUMBER_OF_PROCESSORS").unwrap_or_default();
    format!(
        "{cpu}:{threads}:{}:{vulkan}:{adapters:?}",
        avx2_available(base)
    )
}

async fn measure(base: &Path, model: &str, gpu: bool) -> Result<u64, String> {
    let backend = if gpu {
        "llama_vulkan"
    } else if avx2_available(base) {
        AVX2_DIR
    } else {
        "llama_cpu"
    };
    let original = env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(base.join(backend)).chain(env::split_paths(&original));
    let mut command = Command::new(base.join("azookey-server.exe"));
    command
        .current_dir(base)
        .args(["--benchmark-backend", model])
        .env("PATH", env::join_paths(paths).map_err(|e| e.to_string())?)
        .env("AZOOKEY_ZENZAI_GPU", if gpu { "1" } else { "0" })
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let output = timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "計測がタイムアウトしました")?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("計測プロセスが失敗しました（{}）", output.status));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("benchmark_us=")?.parse::<u64>().ok())
        .filter(|&us| us > 0)
        .ok_or_else(|| "計測結果を取得できませんでした".into())
}

pub async fn run(
    base: &Path,
    selected: ZenzaiModel,
    vulkan: bool,
    hardware: String,
) -> Result<BackendMeasurement, String> {
    let name = serde_json::to_value(selected).map_err(|e| e.to_string())?;
    let model = name.as_str().ok_or("変換モデルが不明です")?;
    let cpu_us = measure(base, model, false).await?;
    let vulkan_us = if vulkan {
        measure(base, model, true).await.ok()
    } else {
        None
    };
    Ok(BackendMeasurement {
        model: selected,
        hardware,
        cpu_us,
        vulkan_us,
    })
}
