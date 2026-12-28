//! The parts of a running VM that its CPUs share.

use crate::acpi;
use crate::cpu::Vcpu;
use crate::devices::flash::Flash;
use crate::devices::fw_cfg::FwCfg;
use crate::devices::ioapic::{self, IoApic};
use crate::devices::pci::{Msi, MsiSink, PciBus};
use crate::devices::ps2::{Ps2Controller, Ps2Keyboard};
use crate::devices::rtc::Rtc;
use crate::devices::serial::SerialConsole;
use crate::devices::vmware::HostClocks;
use crate::memory::GuestMemory;
use crate::wake::{WakeQueue, Waker};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;
use windows::Win32::System::Hypervisor::*;

/// `WakeQueue` source for keyboard input to the serial or PS/2 port. Lower ones are PCI devices.
pub const LEGACY_SOURCE: usize = 31;
const SERIAL_PORTS: std::ops::RangeInclusive<u16> = 0x3F8..=0x3FF;
const SERIAL_IRQ: usize = 4;
const KEYBOARD_IRQ: usize = 1;
/// Port for the firmware's messages
const DEBUG_PORT: u16 = 0x402;
const PM_TIMER_HZ: u128 = 3_579_545;

/// Why a VM stopped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exit {
    Reboot,
    PowerOff,
    /// It did something that is not supported.
    Failed,
}

pub struct Machine<'a> {
    pub memory: &'a GuestMemory,
    pub clocks: &'a HostClocks,
    pci: &'a PciBus,
    firmware: Option<FirmwareDevices<'a>>,
    legacy: Mutex<LegacyDevices>,
    wake_queue: &'a Arc<WakeQueue>,
    device_queues: &'a [Arc<WakeQueue>],
    started: Instant,
    stopping: AtomicBool,
    exit: OnceLock<Exit>,
}

/// What only a machine with firmware has.
pub struct FirmwareDevices<'a> {
    pub flash: &'a Mutex<Flash>,
    pub config: Mutex<FwCfg>,
    pub keyboard: &'a Ps2Keyboard,
}

/// Rarely used devices, all behind one lock.
struct LegacyDevices {
    ioapic: IoApic,
    serial: SerialConsole,
    rtc: Rtc,
    keyboard: Option<Ps2Controller>,
}

impl LegacyDevices {
    fn update_serial_irq(&mut self) {
        self.ioapic.set_line(SERIAL_IRQ, self.serial.has_pending_irq());
    }

    fn update_keyboard_irq(&mut self) {
        if let Some(keyboard) = &self.keyboard {
            // Each byte needs its own edge.
            self.ioapic.set_line(KEYBOARD_IRQ, false);
            self.ioapic.set_line(KEYBOARD_IRQ, keyboard.wants_interrupt());
        }
    }
}

/// Stops the whole VM when a CPU's thread ends, even by a panic.
struct StopOnExit<'a> {
    machine: &'a Machine<'a>,
    vcpus: &'a [Vcpu],
}

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.machine.stopping.store(true, Ordering::Release);
        self.machine.wake_queue.stop();
        self.machine.device_queues.iter().for_each(|queue| queue.stop());
        for vcpu in self.vcpus {
            vcpu.cancel();
        }
    }
}

/// Returns a function that delivers message-signalled interrupts to the CPUs of `partition`.
pub fn interrupt_sink(partition: WHV_PARTITION_HANDLE) -> MsiSink {
    Arc::new(move |msi: &Msi| {
        let delivery_mode = ((msi.data >> 8) & 7) as u64;
        let logical_destination = ((msi.address >> 2) & 1) as u64;
        let control = WHV_INTERRUPT_CONTROL {
            _bitfield: delivery_mode | (logical_destination << 8), // Edge-triggered
            Destination: (msi.address >> 12) & 0xFF,
            Vector: msi.data & 0xFF,
        };
        let size = std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32;
        if let Err(e) = unsafe { WHvRequestInterrupt(partition, &control, size) } {
            eprintln!(
                "[AetherVM] Interrupt {:#x} to {:#x} was refused: {e}",
                msi.data, msi.address
            );
        }
    })
}

impl<'a> Machine<'a> {
    pub fn new(
        partition: WHV_PARTITION_HANDLE,
        memory: &'a GuestMemory,
        pci: &'a PciBus,
        clocks: &'a HostClocks,
        wake_queue: &'a Arc<WakeQueue>,
        device_queues: &'a [Arc<WakeQueue>],
        firmware: Option<FirmwareDevices<'a>>,
    ) -> Self {
        let legacy = LegacyDevices {
            ioapic: IoApic::new(interrupt_sink(partition)),
            serial: SerialConsole::new(Waker::new(wake_queue, LEGACY_SOURCE)),
            rtc: Rtc::default(),
            keyboard: firmware.as_ref().map(|firmware| Ps2Controller::new(firmware.keyboard)),
        };
        Self {
            memory,
            clocks,
            pci,
            firmware,
            legacy: Mutex::new(legacy),
            wake_queue,
            device_queues,
            started: Instant::now(),
            stopping: AtomicBool::new(false),
            exit: OnceLock::new(),
        }
    }

    /// Runs every CPU and every device queue on its own thread until the guest stops or a CPU
    /// fails.
    pub fn run(&self, vcpus: &[Vcpu]) -> windows::core::Result<()> {
        thread::scope(|scope| {
            scope.spawn(|| self.serve(self.wake_queue));
            for queue in self.device_queues {
                scope.spawn(|| self.serve(queue));
            }
            let threads: Vec<_> = vcpus
                .iter()
                .map(|vcpu| {
                    scope.spawn(move || {
                        let _stop = StopOnExit { machine: self, vcpus };
                        vcpu.run_loop(self)
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().expect("CPU thread panicked")).collect()
        })
    }

    /// Notes why the guest stops. The first reason counts.
    pub fn set_exit(&self, exit: Exit) {
        let _ = self.exit.set(exit);
    }

    pub fn exit(&self) -> Exit {
        self.exit.get().copied().unwrap_or(Exit::Failed)
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Handles the devices that ask for attention through `queue`.
    fn serve(&self, queue: &WakeQueue) {
        while let Some(sources) = queue.wait() {
            for source in (0..u32::BITS as usize).filter(|s| sources & (1 << s) != 0) {
                if source == LEGACY_SOURCE {
                    let mut legacy = self.legacy.lock().unwrap();
                    legacy.update_serial_irq();
                    legacy.update_keyboard_irq();
                } else {
                    self.pci.poll(source, self.memory);
                }
            }
        }
    }

    pub fn mmio_read(&self, gpa: u64, size: u8) -> u64 {
        if let Some(offset) = ioapic_offset(gpa) {
            return self.legacy.lock().unwrap().ioapic.read(offset) as u64;
        }
        if let Some(firmware) = &self.firmware {
            let flash = firmware.flash.lock().unwrap();
            if flash.offset(gpa).is_some() {
                return flash.read();
            }
        }
        // Nothing decodes this address: the bus floats high.
        self.pci.mmio_read(gpa, size).unwrap_or(u64::MAX)
    }

    pub fn mmio_write(&self, gpa: u64, size: u8, val: u64) {
        if let Some(offset) = ioapic_offset(gpa) {
            return self.legacy.lock().unwrap().ioapic.write(offset, val as u32);
        }
        if let Some(firmware) = &self.firmware {
            let mut flash = firmware.flash.lock().unwrap();
            if let Some(offset) = flash.offset(gpa) {
                return flash.write(self.memory, offset, val as u8);
            }
        }
        self.pci.mmio_write(gpa, size, val, self.memory)
    }

    /// The result covers `size` bytes; the rest of it is meaningless.
    pub fn io_read(&self, port: u16, size: u8) -> u32 {
        if SERIAL_PORTS.contains(&port) {
            let mut legacy = self.legacy.lock().unwrap();
            let val = legacy.serial.handle_io(port, false, 0);
            legacy.update_serial_irq();
            return 0xFFFF_FF00 | val as u32;
        }
        if PciBus::claims_port(port) {
            return self.pci.io_read(port, size);
        }
        if Rtc::claims_port(port) {
            return 0xFFFF_FF00 | self.legacy.lock().unwrap().rtc.io_read(port) as u32;
        }
        if let Some(firmware) = &self.firmware {
            if FwCfg::claims_port(port) {
                return firmware.config.lock().unwrap().io_read(port);
            }
            if Ps2Controller::claims_port(port) {
                let mut legacy = self.legacy.lock().unwrap();
                let val = legacy.keyboard.as_mut().map_or(0xFF, |keyboard| keyboard.io_read(port));
                if port == Ps2Controller::DATA_PORT {
                    legacy.update_keyboard_irq();
                }
                return val as u32;
            }
            if port == DEBUG_PORT {
                return 0xE9; // Somebody listens
            }
        }
        match port {
            0x600 => 0, // ACPI PM1 event
            acpi::PM1_CONTROL => 1, // ACPI PM1 control: SCI enabled
            0x608 => {
                let nanos = self.started.elapsed().as_nanos();
                (nanos * PM_TIMER_HZ / 1_000_000_000) as u32
            }
            _ => u32::MAX,
        }
    }

    pub fn io_write(&self, port: u16, size: u8, val: u32) {
        if SERIAL_PORTS.contains(&port) {
            let mut legacy = self.legacy.lock().unwrap();
            legacy.serial.handle_io(port, true, val as u8);
            legacy.update_serial_irq();
        } else if PciBus::claims_port(port) {
            self.pci.io_write(port, size, val);
        } else if Rtc::claims_port(port) {
            self.legacy.lock().unwrap().rtc.io_write(port, val as u8);
        } else if let Some(firmware) = &self.firmware {
            if FwCfg::claims_port(port) {
                firmware.config.lock().unwrap().io_write(port, val, self.memory);
            } else if Ps2Controller::claims_port(port) {
                let mut legacy = self.legacy.lock().unwrap();
                legacy.keyboard.iter_mut().for_each(|keyboard| keyboard.io_write(port, val as u8));
                legacy.update_keyboard_irq();
            } else if port == DEBUG_PORT {
                print!("{}", val as u8 as char);
            }
        }
    }
}

fn ioapic_offset(gpa: u64) -> Option<u64> {
    gpa.checked_sub(ioapic::BASE).filter(|&offset| offset < ioapic::SIZE)
}
