//! Raw Evdev Device Discovery & Session Hotplugging Engine (Epoch 4)
//! Discovers, classifies, and asynchronously monitors Linux evdev devices
//! (/dev/input/event*) via inotify without reliance on udev or external daemons.

use crate::KuroganeError;
use std::fs;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceType {
    Keyboard,
    Mouse,
    Touchpad,
    Touchscreen,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub device_type: DeviceType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputHotplugEvent {
    Added(InputDeviceInfo),
    Removed(PathBuf),
}

pub struct InputManager;

impl InputManager {
    /// Classifies an input device from its sysfs capabilities or name.
    pub fn classify_device(sysfs_event_path: &Path, name: &str) -> DeviceType {
        let name_lower = name.to_lowercase();
        if name_lower.contains("keyboard") || name_lower.contains("keypad") {
            return DeviceType::Keyboard;
        }
        if name_lower.contains("touchpad") || name_lower.contains("trackpad") {
            return DeviceType::Touchpad;
        }
        if name_lower.contains("touchscreen") {
            return DeviceType::Touchscreen;
        }
        if name_lower.contains("mouse") || name_lower.contains("trackpoint") {
            return DeviceType::Mouse;
        }

        // Inspect sysfs capabilities
        let dev_dir = sysfs_event_path.join("device");
        let caps_dir = dev_dir.join("capabilities");
        if caps_dir.exists() {
            if let Ok(key_hex) = fs::read_to_string(caps_dir.join("key")) {
                let trimmed = key_hex.trim();
                if trimmed.len() > 20 {
                    return DeviceType::Keyboard;
                }
            }
            if let Ok(rel_hex) = fs::read_to_string(caps_dir.join("rel")) {
                let val = u32::from_str_radix(rel_hex.trim(), 16).unwrap_or(0);
                if val & 0x03 != 0 {
                    return DeviceType::Mouse;
                }
            }
            if let Ok(abs_hex) = fs::read_to_string(caps_dir.join("abs")) {
                let val = u32::from_str_radix(abs_hex.trim(), 16).unwrap_or(0);
                if val != 0 {
                    return DeviceType::Touchscreen;
                }
            }
        }

        DeviceType::Unknown
    }

    /// Scans `/dev/input` and returns all detected input devices.
    pub fn enumerate_devices() -> Vec<InputDeviceInfo> {
        let mut devices = Vec::new();
        let input_dir = Path::new("/dev/input");
        if !input_dir.exists() {
            return devices;
        }

        if let Ok(entries) = fs::read_dir(input_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(fname) = path.file_name().and_then(|f| f.to_str()) {
                    if fname.starts_with("event") {
                        let sysfs_path = PathBuf::from(format!("/sys/class/input/{}", fname));
                        let name = if let Ok(n) = fs::read_to_string(sysfs_path.join("device/name"))
                        {
                            n.trim().to_string()
                        } else {
                            format!("Evdev Device {}", fname)
                        };
                        let device_type = Self::classify_device(&sysfs_path, &name);
                        devices.push(InputDeviceInfo {
                            path,
                            name,
                            device_type,
                        });
                    }
                }
            }
        }

        devices
    }
}

/// Linux inotify-driven asynchronous input hotplug watcher.
pub struct InputHotplugWatcher {
    inotify_fd: RawFd,
    watch_wd: i32,
}

impl InputHotplugWatcher {
    pub fn new() -> Result<Self, KuroganeError> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(KuroganeError::HardwareError("Failed to initialize inotify"));
        }

        let input_path = std::ffi::CString::new("/dev/input").unwrap();
        let wd = unsafe {
            libc::inotify_add_watch(fd, input_path.as_ptr(), libc::IN_CREATE | libc::IN_DELETE)
        };

        Ok(Self {
            inotify_fd: fd,
            watch_wd: wd,
        })
    }

    pub fn poll_events(&self) -> Vec<InputHotplugEvent> {
        let mut events = Vec::new();
        let mut buf = [0u8; 4096];

        let bytes_read = unsafe {
            libc::read(
                self.inotify_fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };

        if bytes_read <= 0 {
            return events;
        }

        let mut offset = 0;
        let total = bytes_read as usize;
        while offset + std::mem::size_of::<libc::inotify_event>() <= total {
            let event = unsafe { &*(buf.as_ptr().add(offset) as *const libc::inotify_event) };

            let name_len = event.len as usize;
            if name_len > 0
                && offset + std::mem::size_of::<libc::inotify_event>() + name_len <= total
            {
                let name_bytes = &buf[offset + std::mem::size_of::<libc::inotify_event>()
                    ..offset + std::mem::size_of::<libc::inotify_event>() + name_len];
                let nul_pos = name_bytes
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_bytes.len());
                let filename = String::from_utf8_lossy(&name_bytes[..nul_pos]);

                if filename.starts_with("event") {
                    let dev_path = PathBuf::from(format!("/dev/input/{}", filename));
                    if event.mask & libc::IN_CREATE != 0 {
                        let sysfs_path = PathBuf::from(format!("/sys/class/input/{}", filename));
                        let name = if let Ok(n) = fs::read_to_string(sysfs_path.join("device/name"))
                        {
                            n.trim().to_string()
                        } else {
                            format!("Evdev Device {}", filename)
                        };
                        let dev_type = InputManager::classify_device(&sysfs_path, &name);
                        events.push(InputHotplugEvent::Added(InputDeviceInfo {
                            path: dev_path,
                            name,
                            device_type: dev_type,
                        }));
                    } else if event.mask & libc::IN_DELETE != 0 {
                        events.push(InputHotplugEvent::Removed(dev_path));
                    }
                }
            }

            offset += std::mem::size_of::<libc::inotify_event>() + name_len;
        }

        events
    }
}

impl Drop for InputHotplugWatcher {
    fn drop(&mut self) {
        if self.watch_wd >= 0 {
            unsafe {
                libc::inotify_rm_watch(self.inotify_fd, self.watch_wd);
            }
        }
        if self.inotify_fd >= 0 {
            unsafe {
                libc::close(self.inotify_fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_device_classification() {
        let dummy = Path::new("/nonexistent");
        assert_eq!(
            InputManager::classify_device(dummy, "AT Translated Set 2 keyboard"),
            DeviceType::Keyboard
        );
        assert_eq!(
            InputManager::classify_device(dummy, "Synaptics TM3276-022 Touchpad"),
            DeviceType::Touchpad
        );
        assert_eq!(
            InputManager::classify_device(dummy, "Logitech USB Optical Mouse"),
            DeviceType::Mouse
        );
        assert_eq!(
            InputManager::classify_device(dummy, "ELAN Touchscreen"),
            DeviceType::Touchscreen
        );
        assert_eq!(
            InputManager::classify_device(dummy, "PC Speaker"),
            DeviceType::Unknown
        );
    }

    #[test]
    fn test_input_enumeration_safety() {
        // Must never panic on any system
        let devices = InputManager::enumerate_devices();
        println!("Enumerated {} input devices", devices.len());
        for dev in devices {
            println!("  Input dev: {:?} ({:?})", dev.name, dev.device_type);
        }
    }

    #[test]
    fn test_input_hotplug_watcher_lifecycle() {
        // Can create watcher and poll safely
        if let Ok(watcher) = InputHotplugWatcher::new() {
            let events = watcher.poll_events();
            assert_eq!(events.len(), 0); // Non-blocking poll returns empty when quiescent
        }
    }
}
