use aethervm_core::boot::load_linux_bzimage;
use aethervm_core::VirtualMachine;
use std::env;
use std::fs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: {} <vmlinuz> [initramfs]", args[0]);
        std::process::exit(1);
    }

    let kernel_bytes = fs::read(&args[1])?;
    let initrd_bytes = match args.get(2) {
        Some(path) => Some(fs::read(path)?),
        None => None,
    };

    let vm = VirtualMachine::new(512 * 1024 * 1024)?; // 512 MB RAM
    let boot_cfg = load_linux_bzimage(&vm.memory, &kernel_bytes, initrd_bytes.as_deref())?;

    vm.init_long_mode(boot_cfg.entry_rip, 0x80000, boot_cfg.boot_params_rsi)?;
    vm.boot()?;

    Ok(())
}