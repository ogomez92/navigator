//! Drive health: the NVMe SMART / Health Information log (log page 02h).
//!
//! **This runs unelevated.** The disk is opened with no access rights and
//! asked through `IOCTL_STORAGE_QUERY_PROPERTY` with
//! `StorageDeviceProtocolSpecificProperty`, which is `FILE_ANY_ACCESS` —
//! the inbox `stornvme` driver answers it for a standard user. The ATA
//! equivalents (`SMART_RCV_DRIVE_DATA`, ATA pass-through) need a
//! read/write handle on the physical drive, i.e. administrator, so SATA
//! disks are reported as not read rather than prompting for UAC on every
//! Alt+Enter.
//!
//! Measured on this machine: both NVMe disks answer; a Samsung T7 behind
//! its USB bridge answers `ERROR_INVALID_FUNCTION` (the bridge speaks SCSI
//! to Windows and does not translate the log request), which is reported
//! as the enclosure not passing health data through.
//!
//! `ProtocolDataRequestSubValue` (the namespace) must be **0**, not the
//! `FFFFFFFFh` "all namespaces" id the NVMe spec uses for this log: with
//! that value the request fails with `ERROR_IO_DEVICE` on both disks.
//!
//! **A USB enclosure is asked a second way, which needs administrator.**
//! When the protocol query is refused on a USB disk, the bridge is sent the
//! NVMe Get Log Page wrapped in its vendor SCSI command through
//! `IOCTL_SCSI_PASS_THROUGH`. That IOCTL demands a read/write handle on
//! `\\.\PhysicalDriveN`, which Windows gives only to administrators (same
//! reason smartctl and CrystalDiskInfo run elevated), so unelevated the
//! open fails with `ERROR_ACCESS_DENIED` and [`HealthError::NeedsAdmin`]
//! comes back — the GUI then offers its elevated helper. Only the ASMedia
//! wrapping (`E6h`, smartmontools' `-d sntasmedia`) is implemented: it is
//! what the Samsung T7 Shield (`04E8:61FB`) answers, per `smartctl
//! --scan-open`. A bridge that answers with garbage instead of an error is
//! caught by [`plausible`].

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{BusTypeNvme, BusTypeUsb};
use windows_sys::Win32::Storage::IscsiDisc::{
    IOCTL_SCSI_PASS_THROUGH, SCSI_IOCTL_DATA_IN, SCSI_PASS_THROUGH,
};
use windows_sys::Win32::System::Ioctl::{
    IOCTL_STORAGE_QUERY_PROPERTY, NVMeDataTypeLogPage, PropertyStandardQuery, ProtocolTypeNvme,
    STORAGE_PROTOCOL_SPECIFIC_DATA, StorageDeviceProtocolSpecificProperty,
};

use super::ErrorModeGuard;
use super::bus::{bus_word, device_descriptor};
use super::eject::{Handle, device_number, ioctl, open_device};

/// NVMe log page identifier of the SMART / Health Information log.
const LOG_HEALTH: u32 = 0x02;
/// The health log is exactly 512 bytes.
const LOG_LEN: usize = 512;

/// The fields of the NVMe health log a user can act on. Counters the spec
/// defines as 128-bit are saturated into `u64` — no real drive gets near.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NvmeHealth {
    /// Critical Warning bit field; the drive's own verdict. 0 = none.
    pub critical_warning: u8,
    /// Composite temperature in kelvin; 0 when the drive doesn't report it.
    pub temperature_kelvin: u16,
    /// Spare capacity left, 0–100 %.
    pub available_spare: u8,
    /// The spare level below which the drive raises a critical warning.
    pub spare_threshold: u8,
    /// Vendor estimate of rated endurance used, %. May exceed 100.
    pub percentage_used: u8,
    /// In units of 1000 × 512 bytes, as the spec counts them.
    pub data_units_read: u64,
    pub data_units_written: u64,
    pub power_cycles: u64,
    pub power_on_hours: u64,
    pub unsafe_shutdowns: u64,
    /// Unrecovered data integrity errors over the drive's lifetime.
    pub media_errors: u64,
    /// Entries ever written to the drive's error information log.
    pub error_log_entries: u64,
    /// Minutes spent above the warning / critical composite temperature.
    pub warning_temp_minutes: u32,
    pub critical_temp_minutes: u32,
}

impl NvmeHealth {
    /// Decode a raw 512-byte health log. `None` when it is short.
    pub fn parse(log: &[u8]) -> Option<Self> {
        if log.len() < LOG_LEN {
            return None;
        }
        let u16_at = |o: usize| u16::from_le_bytes([log[o], log[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes(log[o..o + 4].try_into().unwrap());
        let u128_at = |o: usize| {
            let v = u128::from_le_bytes(log[o..o + 16].try_into().unwrap());
            u64::try_from(v).unwrap_or(u64::MAX)
        };
        Some(Self {
            critical_warning: log[0],
            temperature_kelvin: u16_at(1),
            available_spare: log[3],
            spare_threshold: log[4],
            percentage_used: log[5],
            data_units_read: u128_at(32),
            data_units_written: u128_at(48),
            power_cycles: u128_at(112),
            power_on_hours: u128_at(128),
            unsafe_shutdowns: u128_at(144),
            media_errors: u128_at(160),
            error_log_entries: u128_at(176),
            warning_temp_minutes: u32_at(192),
            critical_temp_minutes: u32_at(196),
        })
    }

    /// Composite temperature in °C, `None` when not reported.
    pub fn temperature_celsius(&self) -> Option<i32> {
        (self.temperature_kelvin != 0).then(|| i32::from(self.temperature_kelvin) - 273)
    }

    pub fn bytes_read(&self) -> u64 {
        self.data_units_read.saturating_mul(512_000)
    }

    pub fn bytes_written(&self) -> u64 {
        self.data_units_written.saturating_mul(512_000)
    }

    /// The Critical Warning bits that are set, in words.
    pub fn warnings(&self) -> Vec<&'static str> {
        const BITS: [&str; 6] = [
            "spare capacity below the drive's threshold",
            "temperature outside the safe range",
            "reliability degraded by media or internal errors",
            "drive has switched itself to read-only",
            "volatile memory backup has failed",
            "persistent memory region is read-only",
        ];
        BITS.iter()
            .enumerate()
            .filter(|(i, _)| self.critical_warning & (1 << i) != 0)
            .map(|(_, w)| *w)
            .collect()
    }
}

/// Why no health log came back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HealthError {
    /// The disk isn't NVMe (or NVMe behind a USB bridge), so there is no
    /// unelevated way to ask it.
    UnsupportedBus { bus: String },
    /// A USB enclosure that only answers SCSI pass-through, which needs a
    /// handle only an administrator can open. Running elevated reads it.
    NeedsAdmin { bus: String },
    /// The query was sent and refused — typically a USB bridge.
    Refused { bus: String, code: u32 },
    /// The volume or its disk could not be opened at all.
    Open { code: u32 },
}

/// Read the health log of the disk holding the volume at `root` (`"C:\"`).
/// A handful of IOCTLs, but a disk can take a moment to answer (a USB
/// bridge waking up), so call it from a worker.
pub fn drive_health(root: &str) -> Result<NvmeHealth, HealthError> {
    let letter = root
        .trim()
        .chars()
        .next()
        .filter(char::is_ascii_alphabetic)
        .ok_or(HealthError::Open { code: 0 })?
        .to_ascii_uppercase();
    let _quiet = ErrorModeGuard::new();

    let vol =
        open_device(&format!("\\\\.\\{letter}:"), 0).map_err(|code| HealthError::Open { code })?;
    let bus = device_descriptor(&vol).map_or(-1, |d| d.0);
    let bus_name = bus_word(bus).to_string();
    if bus != BusTypeNvme && bus != BusTypeUsb {
        return Err(HealthError::UnsupportedBus { bus: bus_name });
    }
    let sdn = device_number(&vol).map_err(|code| HealthError::Open { code })?;
    drop(vol);
    let disk_path = format!("\\\\.\\PhysicalDrive{}", sdn.DeviceNumber);
    let disk = open_device(&disk_path, 0).map_err(|code| HealthError::Open { code })?;

    let refused = match query_health_log(&disk) {
        Ok(log) => {
            return NvmeHealth::parse(&log).ok_or(HealthError::Refused {
                bus: bus_name,
                code: 0,
            });
        }
        Err(code) => code,
    };
    drop(disk);
    if bus != BusTypeUsb {
        return Err(HealthError::Refused {
            bus: bus_name,
            code: refused,
        });
    }

    // The bridge didn't translate the protocol query; ask it in its own
    // dialect. The read/write open is the part that needs administrator.
    let disk = match open_device(&disk_path, GENERIC_READ | GENERIC_WRITE) {
        Ok(h) => h,
        Err(ERROR_ACCESS_DENIED) => return Err(HealthError::NeedsAdmin { bus: bus_name }),
        Err(code) => return Err(HealthError::Open { code }),
    };
    let log = asmedia_health_log(&disk).map_err(|code| HealthError::Refused {
        bus: bus_name.clone(),
        code,
    })?;
    NvmeHealth::parse(&log)
        .filter(plausible)
        .ok_or(HealthError::Refused {
            bus: bus_name,
            code: 0,
        })
}

/// Whether a log read through a bridge looks like a health log rather than
/// whatever the bridge had in its buffer: percentages in range, and not all
/// zero (a drive that has been powered on has at least one power cycle).
fn plausible(h: &NvmeHealth) -> bool {
    h.available_spare <= 100 && h.spare_threshold <= 100 && h.power_cycles > 0
}

/// The ASMedia ASM236x wrapping of an NVMe admin command, as smartmontools
/// sends it (`sntasmedia_device::nvme_pass_through`): `E6h`, the NVMe
/// opcode in byte 1, CDW10's low byte in byte 3 and its third byte in
/// byte 7. For Get Log Page (opcode 02h) CDW10 is the log id plus
/// NUMDL = dwords − 1 in bits 16..: `0x007F_0002` for the 512-byte health
/// log. The bridge returns at most 512 bytes per command, which is exactly
/// this log.
fn asmedia_cdb() -> [u8; 16] {
    const OPCODE_GET_LOG_PAGE: u8 = 0x02;
    let cdw10: u32 = LOG_HEALTH | ((LOG_LEN as u32 / 4 - 1) << 16);
    let mut cdb = [0u8; 16];
    cdb[0] = 0xE6;
    cdb[1] = OPCODE_GET_LOG_PAGE;
    cdb[3] = cdw10 as u8;
    cdb[7] = (cdw10 >> 16) as u8;
    cdb
}

/// `SCSI_PASS_THROUGH` header, sense buffer, then the data — one buffer,
/// buffered method, offsets measured from its start.
fn asmedia_health_log(disk: &Handle) -> Result<Vec<u8>, u32> {
    const SENSE_LEN: usize = 32;
    let header = std::mem::size_of::<SCSI_PASS_THROUGH>();
    let sense_at = header;
    let data_at = (sense_at + SENSE_LEN).next_multiple_of(8);
    let total = data_at + LOG_LEN;
    let mut buf: Vec<u64> = vec![0; total.div_ceil(8)];
    let len = (buf.len() * 8) as u32;
    let cdb = asmedia_cdb();
    let spt = SCSI_PASS_THROUGH {
        Length: header as u16,
        ScsiStatus: 0,
        PathId: 0,
        TargetId: 0,
        Lun: 0,
        CdbLength: cdb.len() as u8,
        SenseInfoLength: SENSE_LEN as u8,
        DataIn: SCSI_IOCTL_DATA_IN as u8,
        DataTransferLength: LOG_LEN as u32,
        TimeOutValue: 10,
        DataBufferOffset: data_at,
        SenseInfoOffset: sense_at as u32,
        Cdb: cdb,
    };
    unsafe { std::ptr::write_unaligned(buf.as_mut_ptr().cast::<SCSI_PASS_THROUGH>(), spt) };
    let ptr = buf.as_mut_ptr().cast::<std::ffi::c_void>();
    ioctl(disk, IOCTL_SCSI_PASS_THROUGH, ptr, len, ptr, len)?;

    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8) };
    let reply = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<SCSI_PASS_THROUGH>()) };
    // A CHECK CONDITION is the bridge rejecting the vendor command: report
    // the SCSI status the way the other paths report a Win32 code.
    if reply.ScsiStatus != 0 {
        return Err(u32::from(reply.ScsiStatus));
    }
    if (reply.DataTransferLength as usize) < LOG_LEN {
        return Err(0);
    }
    Ok(bytes[data_at..data_at + LOG_LEN].to_vec())
}

/// `STORAGE_PROPERTY_QUERY` header (PropertyId + QueryType) in front of
/// the protocol block; the reply is a `STORAGE_PROTOCOL_DATA_DESCRIPTOR`
/// (Version + Size) in front of the same block, so both put it at 8.
const HEADER: usize = 8;
const PROTO: usize = std::mem::size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>();

fn query_health_log(disk: &super::eject::Handle) -> Result<Vec<u8>, u32> {
    let total = HEADER + PROTO + LOG_LEN;
    // u64 backing for alignment; both directions use one buffer layout.
    let mut buf: Vec<u64> = vec![0; total.div_ceil(8)];
    let len = (buf.len() * 8) as u32;
    {
        let bytes: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 8) };
        bytes[0..4].copy_from_slice(&StorageDeviceProtocolSpecificProperty.to_le_bytes());
        bytes[4..8].copy_from_slice(&PropertyStandardQuery.to_le_bytes());
        let proto = STORAGE_PROTOCOL_SPECIFIC_DATA {
            ProtocolType: ProtocolTypeNvme,
            DataType: NVMeDataTypeLogPage as u32,
            ProtocolDataRequestValue: LOG_HEALTH,
            ProtocolDataRequestSubValue: 0,
            ProtocolDataOffset: PROTO as u32,
            ProtocolDataLength: LOG_LEN as u32,
            FixedProtocolReturnData: 0,
            ProtocolDataRequestSubValue2: 0,
            ProtocolDataRequestSubValue3: 0,
            ProtocolDataRequestSubValue4: 0,
        };
        unsafe {
            std::ptr::write_unaligned(
                bytes[HEADER..]
                    .as_mut_ptr()
                    .cast::<STORAGE_PROTOCOL_SPECIFIC_DATA>(),
                proto,
            );
        }
    }
    let ptr = buf.as_mut_ptr().cast::<std::ffi::c_void>();
    ioctl(disk, IOCTL_STORAGE_QUERY_PROPERTY, ptr, len, ptr, len)?;

    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8) };
    let reply = unsafe {
        std::ptr::read_unaligned(
            bytes[HEADER..]
                .as_ptr()
                .cast::<STORAGE_PROTOCOL_SPECIFIC_DATA>(),
        )
    };
    let start = HEADER + reply.ProtocolDataOffset as usize;
    let n = (reply.ProtocolDataLength as usize).min(LOG_LEN);
    if n < LOG_LEN || start + n > bytes.len() {
        return Err(0);
    }
    Ok(bytes[start..start + n].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> Vec<u8> {
        let mut l = vec![0u8; LOG_LEN];
        l[0] = 0b0000_0101;
        l[1..3].copy_from_slice(&335u16.to_le_bytes());
        l[3] = 77;
        l[4] = 25;
        l[5] = 1;
        l[48..64].copy_from_slice(&97_412_945u128.to_le_bytes());
        l[128..144].copy_from_slice(&4554u128.to_le_bytes());
        l[144..160].copy_from_slice(&46u128.to_le_bytes());
        l[160..176].copy_from_slice(&228u128.to_le_bytes());
        l[176..192].copy_from_slice(&u128::MAX.to_le_bytes());
        l[192..196].copy_from_slice(&7u32.to_le_bytes());
        l
    }

    #[test]
    fn parses_the_spec_offsets() {
        let h = NvmeHealth::parse(&log()).unwrap();
        assert_eq!(h.temperature_celsius(), Some(62));
        assert_eq!(
            (h.available_spare, h.spare_threshold, h.percentage_used),
            (77, 25, 1)
        );
        assert_eq!(h.power_on_hours, 4554);
        assert_eq!(h.unsafe_shutdowns, 46);
        assert_eq!(h.media_errors, 228);
        assert_eq!(h.error_log_entries, u64::MAX, "128-bit counters saturate");
        assert_eq!(h.warning_temp_minutes, 7);
        assert_eq!(h.bytes_written(), 97_412_945 * 512_000);
        assert_eq!(
            h.warnings(),
            vec![
                "spare capacity below the drive's threshold",
                "reliability degraded by media or internal errors"
            ]
        );
    }

    #[test]
    fn asmedia_cdb_matches_smartmontools_for_the_health_log() {
        // E6, Get Log Page, LID 02h in byte 3, NUMDL 7Fh (128 dwords) in byte 7.
        let cdb = asmedia_cdb();
        assert_eq!(&cdb[..8], &[0xE6, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x7F]);
        assert!(cdb[8..].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_bridge_answering_garbage_is_not_a_health_log() {
        let good = NvmeHealth::parse(&log()).unwrap();
        assert!(!plausible(&good), "fixture has no power cycles");
        let mut l = log();
        l[112..128].copy_from_slice(&422u128.to_le_bytes());
        assert!(plausible(&NvmeHealth::parse(&l).unwrap()));
        assert!(!plausible(&NvmeHealth::parse(&[0u8; LOG_LEN]).unwrap()));
        let mut l = vec![0xFFu8; LOG_LEN];
        l[112] = 1;
        assert!(!plausible(&NvmeHealth::parse(&l).unwrap()), "spare 255%");
    }

    #[test]
    fn a_short_log_is_rejected() {
        assert!(NvmeHealth::parse(&[0u8; 100]).is_none());
    }

    #[test]
    fn zero_kelvin_means_unreported() {
        let mut l = log();
        l[1] = 0;
        l[2] = 0;
        assert_eq!(NvmeHealth::parse(&l).unwrap().temperature_celsius(), None);
    }

    #[test]
    fn the_system_drive_answers_or_says_why() {
        // Not an assertion about the hardware: this machine's C: is NVMe
        // and answers, a SATA CI box reports UnsupportedBus. Either way it
        // must return, not hang.
        let r = drive_health("C:\\");
        eprintln!("D: {:?}", drive_health("D:\\"));
        eprintln!("{r:?}");
    }
}
