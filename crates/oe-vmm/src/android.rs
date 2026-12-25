//! Gets one of Google's Android system images ready to start.
//!
//! The image stays as it is. What the device writes goes to files in a folder of its own, which this
//! makes when the device starts for the first time.

use std::fs::File;
use std::io::{Error, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oe_formats::mkfs::{self, Entry};

use crate::disk::{self, Image};
use crate::virtio;
use crate::virtio::blk::Disk;

/// Which image to start, and for whom.
pub struct Android {
    /// The folder of the system image, as Google's download unpacks it.
    pub image: PathBuf,
    /// The folder with what this device has written.
    pub data: PathBuf,
    /// How much room the user has on a new device, in bytes. It is rounded up to a multiple of 128 MB.
    pub room: u64,
    /// The public key of the user's adb, as `adbkey.pub` has it, for an image that asks who is calling.
    pub adb_key: Option<String>,
    /// None if nobody draws for this machine.
    pub screen: Option<Screen>,
}

/// The screen of the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    /// How many of its points make an inch. Android draws everything larger when there are more.
    pub density: u32,
}

impl Screen {
    /// What Android asks for while it starts, besides the size, which it learns from the renderer.
    pub fn properties(&self) -> Vec<(String, String)> {
        // The second says that the phone has no buttons, so Android draws its own.
        let properties = [
            ("qemu.sf.lcd_density", self.density.to_string()),
            ("qemu.hw.mainkeys", "0".to_string()),
            ("qemu.sf.fake_camera", "back".to_string()),
        ];
        properties.map(|(name, value)| (name.to_string(), value)).to_vec()
    }
}

/// What the machine needs to run Android.
pub struct Ready {
    /// It has no sockets to us, so its adb calls us through a pipe.
    pub old: bool,
    /// The disks, each with its place on the PCI bus.
    pub disks: Vec<(u8, Box<dyn virtio::Device>)>,
}

/// What it needs to start it.
#[derive(Default)]
pub struct Boot {
    pub kernel: Vec<u8>,
    pub ramdisk: Vec<u8>,
    pub command_line: String,
}

// The places of the disks. Android names them by their place: the first and the fourth in the settings
// below, the fourth in its list of partitions too. Linux gives them letters in this order, and Android
// keeps the user's data on the third.
const SYSTEM: u8 = 3;
const CACHE: u8 = 4;
const USERDATA: u8 = 5;
const METADATA: u8 = 6;
const VENDOR: u8 = 7;

/// The first place that is free for other devices.
pub const FREE_SLOT: u8 = 8;

const CACHE_SIZE: u64 = 66 << 20;

/// What Android's kernel is told. The rest of its command line is built into it.
const COMMAND_LINE: &str = "8250.nr_uarts=1 console=ttyS0,115200 printk.devkmsg=on loop.max_part=7";

/// What Android itself is told, besides what comes with the image.
const SETTINGS: [(&str, &str); 9] = [
    ("androidboot.hardware", "ranchu"),
    ("androidboot.boot_devices", "pci0000:00/0000:00:03.0 pci0000:00/0000:00:06.0"),
    ("androidboot.serialno", "EMULATOR37X1X11X0"),
    ("androidboot.veritymode", "enforcing"),
    ("androidboot.qemu", "1"),
    ("androidboot.logcat", "*:V"),
    ("androidboot.dalvik.vm.heapsize", "576m"),
    // Its Wi-Fi is the one of `virtio::wifi`.
    ("androidboot.qemu.virtiowifi", "1"),
    // It has a camera that shows a picture of its own. Apps that find none at all may crash.
    ("androidboot.qemu.legacy_fake_camera", "1"),
];

/// What it is told when there is a screen: drawing commands go through shared memory, there is OpenGL ES 3.0,
/// apps draw with it, and the screen shows 60 pictures a second.
const DRAWING: [(&str, &str); 5] = [
    ("androidboot.hardware.gltransport", "asg"),
    ("androidboot.qemu.gltransport.name", "asg"),
    ("androidboot.opengles.version", "196608"),
    ("androidboot.debug.hwui.renderer", "skiagl"),
    ("androidboot.qemu.vsync", "60"),
];

/// Both of these for Android 11. There each setting comes twice: as `ro.kernel.<name>`, and as `ro.boot.<name>`
/// if it starts with `androidboot.`.
const OLD_SETTINGS: [(&str, &str); 10] = [
    ("qemu", "1"),
    ("android.qemud", "1"),
    ("androidboot.hardware", "ranchu"),
    ("androidboot.boot_devices", "pci0000:00/0000:00:03.0"),
    ("androidboot.serialno", "EMULATOR37X1X11X0"),
    ("androidboot.veritymode", "enforcing"),
    ("qemu.dalvik.vm.heapsize", "576m"),
    ("qemu.virtiowifi", "1"),
    ("qemu.settings.system.screen_off_timeout", "2147483647"),
    ("qemu.legacy_fake_camera", "1"),
];
const OLD_DRAWING: [(&str, &str); 6] = [
    ("qemu.gles", "1"),
    ("qemu.gltransport", "asg"),
    ("androidboot.hardware.gltransport", "asg"),
    ("qemu.opengles.version", "196608"),
    ("qemu.uirenderer", "skiagl"),
    ("qemu.vsync", "60"),
];

/// The last version of Android, by the number of its interfaces, that is "old" here: it reads its settings from
/// the kernel's command line and not from behind the ramdisk, and knows no [sockets](crate::virtio::vsock) to
/// us, only [pipes](crate::goldfish::pipe).
const OLD: u32 = 30;

impl Android {
    /// The user's key alone. The file also says whose it is, which is none of Android's business.
    fn key(&self) -> Option<&str> {
        self.adb_key.as_deref()?.split_whitespace().next()
    }

    /// Makes the disk of a new device. An old Android finds two things there that it does not take from its
    /// settings: the key of the user's adb, and the Wi-Fi network that the image comes with. Android itself sees to
    /// it that everything there is labelled.
    fn furnish(&self, disk: &mut File, size: u64, old: bool) -> Result<()> {
        const SYSTEM: u16 = 1000;
        const WIFI: u16 = 1010;
        const SHELL: u16 = 2000;
        const MISC: u16 = 9998;
        let entry = |path, mode, user, group, content| Entry { path, mode, user, group, content };
        let key = self.key().map(|key| format!("{key}\n"));
        let network = read(&self.image.join("data/misc/wifi/WifiConfigStore.xml")).ok();
        let mut entries = Vec::new();
        if old {
            entries.push(entry("/misc", 0o1771, SYSTEM, MISC, None));
            if let Some(key) = &key {
                entries.push(entry("/misc/adb", 0o2750, SYSTEM, SHELL, None));
                entries.push(entry("/misc/adb/adb_keys", 0o640, SYSTEM, SHELL, Some(key.as_bytes())));
            }
            if let Some(network) = &network {
                entries.push(entry("/misc/wifi", 0o770, WIFI, WIFI, None));
                entries.push(entry("/misc/wifi/WifiConfigStore.xml", 0o660, SYSTEM, WIFI, Some(network)));
            }
        }
        mkfs::ext4(disk, size, &identity()?, &entries)
    }

    /// The device's own disks.
    pub fn own_files(&self) -> [PathBuf; 3] {
        ["cache.img", "userdata.img", "metadata.img"].map(|name| self.data.join(name))
    }

    /// The files of the image that Android is made of.
    pub fn image_files(&self) -> [PathBuf; 4] {
        ["kernel-ranchu", "ramdisk.img", "system.img", "vendor.img"].map(|name| self.image.join(name))
    }

    /// Opens the disks, and makes the device's own if there are none yet.
    pub fn prepare(&self) -> Result<Ready> {
        std::fs::create_dir_all(&self.data)?;
        let [cache, userdata, metadata] = self.own_files();
        once(&cache, |new| disk::create(new, CACHE_SIZE).map(drop))?;
        once(&metadata, |new| std::fs::copy(self.image.join("encryptionkey.img"), new).map(drop))?;
        let properties = read(&self.image.join("build.prop")).unwrap_or_default();
        let old = version(&properties).is_some_and(|version| version <= OLD);
        once(&userdata, |new| {
            let size = self.room.next_multiple_of(mkfs::GROUP).max(mkfs::GROUP);
            self.furnish(&mut disk::create(new, size)?, size, old)
        })?;
        let disk = |slot, name: &str, image: Image| (slot, Box::new(Disk::new(image, name)) as Box<dyn virtio::Device>);
        let original = |name: &str| open(&self.image.join(name), Image::read_only);
        Ok(Ready {
            old,
            disks: vec![
                disk(SYSTEM, "system", original("system.img")?),
                disk(CACHE, "cache", open(&cache, Image::writable)?),
                disk(USERDATA, "userdata", open(&userdata, Image::writable)?),
                disk(METADATA, "metadata", open(&metadata, Image::writable)?),
                disk(VENDOR, "vendor", original("vendor.img")?),
            ],
        })
    }

    /// Reads what an Android starts with. `old` is what [`prepare`](Android::prepare) has found.
    pub fn boot(&self, old: bool) -> Result<Boot> {
        let (always, drawing) = if old { (&OLD_SETTINGS[..], &OLD_DRAWING[..]) } else { (&SETTINGS[..], &DRAWING[..]) };
        let drawing = self.screen.iter().flat_map(|_| drawing);
        let mut settings: Vec<(String, String)> =
            always.iter().chain(drawing).map(|(name, value)| ((*name).to_string(), (*value).to_string())).collect();
        settings.extend(checksums(&read(&self.image.join("VerifiedBootParams.textproto")).unwrap_or_default()));
        if let Some(key) = self.key().filter(|_| !old) {
            settings.push(("androidboot.qemu.adb.pubkey".to_string(), key.to_string()));
        }
        let mut ramdisk = read(&self.image.join("ramdisk.img"))?;
        let mut command_line = COMMAND_LINE.to_string();
        if old {
            command_line.extend(settings.iter().map(|(name, value)| format!(" {name}={value}")));
        } else {
            append_settings(&mut ramdisk, &settings);
        }
        Ok(Boot { kernel: read(&self.image.join("kernel-ranchu"))?, ramdisk, command_line })
    }
}

/// Adds the file's name to an error, which Windows leaves out.
fn open<T>(path: &Path, action: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    action(path).map_err(|error| Error::new(error.kind(), format!("{}: {error}", path.display())))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    open(path, |path| std::fs::read(path))
}

/// Makes a file unless it is there. It gets its name when it is complete, so that a crash halfway does
/// not leave half a disk behind.
fn once(path: &Path, make: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    let new = path.with_extension("new");
    open(&new, |new| {
        match std::fs::remove_file(new) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        make(new)?;
        std::fs::rename(new, path)
    })
}

/// The version of Android in an image, by the number of its interfaces.
fn version(properties: &[u8]) -> Option<u32> {
    let text = String::from_utf8_lossy(properties);
    text.lines().find_map(|line| line.trim().strip_prefix("ro.build.version.sdk=")?.parse().ok())
}

fn identity() -> Result<mkfs::Identity> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|error| Error::other(error.to_string()))?;
    let (uuid, hash_seed) = random.split_at(16);
    let mut uuid: [u8; 16] = uuid.try_into().expect("half of 32");
    // The marks of a random UUID.
    uuid[6] = uuid[6] & 0x0F | 0x40;
    uuid[8] = uuid[8] & 0x3F | 0x80;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as u32;
    Ok(mkfs::Identity { uuid, hash_seed: hash_seed.try_into().expect("half of 32"), now })
}

/// The settings with which Android checks that its partitions are the ones Google signed: lines like
/// `param: "androidboot.vbmeta.size=6656"`.
fn checksums(file: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(file)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("param:")?.trim().trim_matches('"').split_once('='))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// Puts settings behind the ramdisk in the form Linux calls "bootconfig": the text, its size, its
/// checksum and a mark.
fn append_settings(ramdisk: &mut Vec<u8>, settings: &[(String, String)]) {
    let mut text: Vec<u8> = settings.iter().flat_map(|(name, value)| format!("{name}=\"{value}\"\n").into_bytes()).collect();
    // The text ends with a zero, and the numbers behind it lie at a multiple of four.
    let end = (ramdisk.len() + text.len() + 1).next_multiple_of(4);
    text.resize(end - ramdisk.len(), 0);
    let sum = text.iter().fold(0u32, |sum, byte| sum.wrapping_add(u32::from(*byte)));
    ramdisk.extend_from_slice(&text);
    ramdisk.extend_from_slice(&(text.len() as u32).to_le_bytes());
    ramdisk.extend_from_slice(&sum.to_le_bytes());
    ramdisk.extend_from_slice(b"#BOOTCONFIG\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_go_behind_the_ramdisk() {
        let mut ramdisk = b"files".to_vec();
        append_settings(&mut ramdisk, &[("a.b".to_string(), "c d".to_string())]);
        let text = b"a.b=\"c d\"\n\0";
        let sum: u32 = text.iter().map(|byte| u32::from(*byte)).sum();
        assert_eq!(ramdisk, [b"files", &text[..], &11u32.to_le_bytes(), &sum.to_le_bytes(), b"#BOOTCONFIG\n"].concat());
    }

    #[test]
    fn checksums_come_with_the_image() {
        let file = b"# comment\nmajor_version: 2\nparam: \"androidboot.vbmeta.size=6656\"\nparam: \"androidboot.vbmeta.hash_alg=sha256\"\n";
        let expected = [("androidboot.vbmeta.size", "6656"), ("androidboot.vbmeta.hash_alg", "sha256")];
        assert_eq!(checksums(file), expected.map(|(name, value)| (name.to_string(), value.to_string())));
    }

    #[test]
    fn android_11_is_told_on_the_command_line() {
        let folder = tempfile::tempdir().unwrap();
        let image = folder.path().to_path_buf();
        for name in ["kernel-ranchu", "ramdisk.img", "system.img", "vendor.img", "encryptionkey.img"] {
            std::fs::write(image.join(name), [1; 1024]).unwrap();
        }
        std::fs::write(image.join("VerifiedBootParams.textproto"), "param: \"androidboot.vbmeta.size=6144\"\n").unwrap();
        std::fs::write(image.join("build.prop"), "a=b\r\nro.build.version.sdk=30\r\n").unwrap();
        let screen = Some(Screen { width: 720, height: 1280, density: 320 });
        let android = Android { image, data: folder.path().join("device"), room: 1, adb_key: Some("the-key me@pc".to_string()), screen };
        assert!(android.prepare().unwrap().old);
        let boot = android.boot(true).unwrap();
        assert_eq!(boot.ramdisk, [1; 1024]);
        for setting in ["qemu=1", "androidboot.hardware=ranchu", "qemu.gltransport=asg", "androidboot.vbmeta.size=6144"] {
            assert!(boot.command_line.split(' ').any(|word| word == setting), "{setting}");
        }
        assert!(boot.command_line.len() < 2048, "Linux 5.4 takes no longer one");
        // It does not look for the key there, but on its disk.
        assert!(!boot.command_line.contains("the-key"));
        let disk = std::fs::read(android.data.join("userdata.img")).unwrap();
        assert!(disk.chunks(4096).any(|block| block.starts_with(b"the-key\n\0")));
    }

    #[test]
    fn a_device_gets_its_disks_once() {
        let folder = tempfile::tempdir().unwrap();
        let image = folder.path().join("image");
        std::fs::create_dir(&image).unwrap();
        for name in ["kernel-ranchu", "ramdisk.img", "system.img", "vendor.img", "encryptionkey.img"] {
            std::fs::write(image.join(name), [1; 1024]).unwrap();
        }
        let android = Android { image, data: folder.path().join("device"), room: 1, adb_key: None, screen: None };
        let ready = android.prepare().unwrap();
        assert_eq!(ready.disks.iter().map(|disk| disk.0).collect::<Vec<_>>(), [3, 4, 5, 6, 7]);
        assert!(android.prepare().is_err(), "another machine has these disks");
        drop(ready);

        let userdata = android.data.join("userdata.img");
        assert_eq!(std::fs::metadata(&userdata).unwrap().len(), mkfs::GROUP);
        Image::writable(&userdata).unwrap().write(0, b"mine").unwrap();
        drop(android.prepare().unwrap());
        let mut start = [0; 4];
        Image::read_only(&userdata).unwrap().read(0, &mut start).unwrap();
        assert_eq!(&start, b"mine");
    }
}
