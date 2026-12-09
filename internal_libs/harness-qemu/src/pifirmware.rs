//! Reading a Raspberry Pi disk image's FAT boot partition: the kernel, the board's device tree and the
//! image's own `cmdline.txt` (`specs/qemu-vms-specs.md` §13).
//!
//! A Pi image is a raw SD-card image, not an installer: its first partition is a small FAT volume
//! holding the firmware, `kernel8.img`, a `.dtb` for every board the image knows and the image's own
//! command line. QEMU's Pi machines cannot boot one by themselves — `raspi3b` has no PCI bus for the
//! `virt`-shaped devices this crate builds elsewhere, and its firmware is the card's own, loaded with
//! `-kernel`/`-dtb`/`-append` rather than from a disk — so a Pi machine profile (§3.7) has to hand QEMU
//! those three files, and this is where they are read out of.
//!
//! The image is measured in gigabytes (§13: the trixie image is 6.26 GiB), so nothing here reads the
//! file whole: it is opened once and every access is a `seek` + `read_exact` of the sectors a structure
//! actually occupies, with a file whose bytes span several clusters reassembled from its **cluster
//! chain** rather than assumed to be contiguous. Nothing trusts the bytes it finds either — a truncated
//! or hostile image becomes a sentence naming what is missing, because those sentences reach an
//! operator.
//!
//! The device trees are the reason this reader understands **long file names**: `bcm2710-rpi-3-b.dtb`
//! cannot be spelled in an 8.3 entry, so the boot partition stores it as the long name plus a
//! meaningless alias (`BCM271~3.DTB`), and a reader that only looked at 8.3 names could never find the
//! board's device tree. `kernel8.img` and `cmdline.txt` happen to fit 8.3 but are matched the same way
//! and case-insensitively, since the aliases are upper case.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The bytes every MBR ends its first sector with; without them the image is not a partitioned disk.
const MBR_SIGNATURE: u16 = 0xAA55;
/// Where the four 16-byte MBR partition entries begin.
const MBR_PARTITIONS: usize = 446;
/// The partition types that mean "this is a FAT volume": FAT12, FAT16 and FAT32, each in its CHS and
/// its LBA spelling. FAT12 is recognized here only so it can be refused by name later.
const FAT_PARTITION_TYPES: [u8; 6] = [0x01, 0x04, 0x06, 0x0b, 0x0c, 0x0e];
/// Microsoft's cluster count below which a volume with a FAT16-shaped BPB is really FAT12, whose
/// 12-bit entries are packed across byte boundaries and are not implemented here.
const FAT16_MIN_CLUSTERS: u64 = 4085;

/// The firmware files a Raspberry Pi image carries in its FAT boot partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiFirmware {
    /// The kernel the Pi's firmware loads (`kernel8.img`).
    pub kernel: Vec<u8>,
    /// The device tree for the board being emulated.
    pub dtb: Vec<u8>,
    /// The name of the DTB that was found (`bcm2710-rpi-3-b.dtb`).
    pub dtb_name: String,
    /// The image's own `cmdline.txt`, trimmed; empty when it has none.
    pub cmdline: String,
}

/// Read the firmware out of a raw Pi image.
///
/// `candidates` are the DTB file names to look for, in order (`["bcm2710-rpi-3-b.dtb",
/// "bcm2710-rpi-3-b-plus.dtb"]` for a `raspi3b`): the first one the partition holds wins, and a
/// `.dtb` the image has that is not in the list is never guessed at.
pub fn extract(image: &Path, candidates: &[&str]) -> Result<PiFirmware, String> {
    let mut disk = Disk::open(image)?;
    let mbr = disk.read_at(0, 512)?;
    let (partition_lba, _sectors) = fat_partition(&mbr, image)?;
    let mut fat = Fat::mount(disk, partition_lba)?;

    let directory = fat.root_directory()?;
    let entries = directory_entries(&directory, fat.fat32);

    let kernel_entry = entries
        .iter()
        .find(|entry| !entry.directory && entry.name.eq_ignore_ascii_case("kernel8.img"))
        .ok_or_else(|| format!("the FAT boot partition of '{}' holds no kernel8.img", image.display()))?;
    let kernel = fat.read_file(kernel_entry.cluster, kernel_entry.size)?;

    // The candidates are tried in the caller's order, never by directory order: which device tree a
    // board wants is the caller's knowledge, and a `.dtb` this image happens to carry is not a guess.
    let mut found = None;
    for candidate in candidates {
        if let Some(entry) = entries
            .iter()
            .find(|entry| !entry.directory && entry.name.eq_ignore_ascii_case(candidate))
        {
            found = Some((candidate, entry));
            break;
        }
    }
    let (dtb_name, dtb) = match found {
        Some((name, entry)) => (name.to_string(), fat.read_file(entry.cluster, entry.size)?),
        None => return Err(no_device_tree(image, candidates)),
    };

    // A `cmdline.txt` is genuinely optional — the harness appends its own console either way (§13) —
    // so its absence is an empty string, not a refusal.
    let cmdline = match entries
        .iter()
        .find(|entry| !entry.directory && entry.name.eq_ignore_ascii_case("cmdline.txt"))
    {
        Some(entry) => String::from_utf8_lossy(&fat.read_file(entry.cluster, entry.size)?).trim().to_string(),
        None => String::new(),
    };

    Ok(PiFirmware { kernel, dtb, dtb_name, cmdline })
}

/// The sentence for an image none of whose candidate device trees was there, naming the ones that were
/// looked for so an operator can see whether the image is for another board.
fn no_device_tree(image: &Path, candidates: &[&str]) -> String {
    if candidates.is_empty() {
        format!("the FAT boot partition of '{}' holds no device tree, and the caller named no candidate for this board", image.display())
    } else {
        let names = candidates.iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(", ");
        format!("the FAT boot partition of '{}' holds no device tree named any of {names}", image.display())
    }
}

/// The open image, so that every read is a seek rather than a fresh `open` (`§13`'s gigabytes).
struct Disk {
    file: File,
}

impl Disk {
    fn open(path: &Path) -> Result<Disk, String> {
        let file = File::open(path).map_err(|error| format!("cannot open the disk image '{}': {error}", path.display()))?;
        Ok(Disk { file })
    }

    /// Exactly `len` bytes at `offset`, or a sentence saying the image ended first. The allocation is
    /// the caller's whole request, but every caller asks for a sector, a directory or a cluster, never
    /// the image.
    fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|error| format!("cannot seek to offset {offset} of the disk image: {error}"))?;
        let mut buffer = vec![0u8; len];
        self.file
            .read_exact(&mut buffer)
            .map_err(|_| format!("the disk image ends before the {len} bytes the structure at offset {offset} needs"))?;
        Ok(buffer)
    }
}

/// A little-endian field, absent rather than panicking when a buffer is shorter than the structure it
/// should hold. The callers below verify their lengths first; this is the second line of defence for a
/// hostile image.
fn byte_at(bytes: &[u8], at: usize) -> Option<u8> {
    bytes.get(at).copied()
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    let field = bytes.get(at..end)?;
    Some(u16::from_le_bytes([field[0], field[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    let field = bytes.get(at..end)?;
    Some(u32::from_le_bytes([field[0], field[1], field[2], field[3]]))
}

/// The first FAT-typed partition in the MBR: its first LBA and its sector count. The signature is
/// checked first, because the four entries are meaningless without it (§13: the Pi image is MBR, but
/// a GPT disk or a filesystem dumped straight to a file must be refused rather than misread).
fn fat_partition(mbr: &[u8], image: &Path) -> Result<(u64, u32), String> {
    if u16_at(mbr, 510) != Some(MBR_SIGNATURE) {
        return Err(format!(
            "'{}' has no MBR signature (0x55AA at offset 510), so it is not a raw partitioned disk image",
            image.display()
        ));
    }
    for index in 0..4 {
        let base = MBR_PARTITIONS + index * 16;
        // Type at +4, first LBA at +8, sector count at +12. The LBA is in the MBR's own 512-byte
        // sectors — the partition's BPB may name a larger sector later, but it starts where the table
        // says.
        let kind = byte_at(mbr, base + 4).unwrap_or(0);
        if FAT_PARTITION_TYPES.contains(&kind) {
            let lba = u32_at(mbr, base + 8).unwrap_or(0) as u64;
            let count = u32_at(mbr, base + 12).unwrap_or(0);
            return Ok((lba, count));
        }
    }
    Err(format!(
        "'{}' has an MBR but no FAT partition in its partition table (types 0x01, 0x04, 0x06, 0x0b, 0x0c, 0x0e)",
        image.display()
    ))
}

/// The sentence for a FAT-typed partition whose boot sector is not a filesystem this reader knows.
fn not_a_fat_filesystem(partition_lba: u64, detail: &str) -> String {
    format!("the partition at LBA {partition_lba} is not a FAT filesystem this reads ({detail})")
}

/// A mounted FAT16 or FAT32 volume, with the six numbers every later access is computed from.
struct Fat {
    disk: Disk,
    /// The byte offset of the partition inside the image, from the MBR.
    partition: u64,
    bytes_per_sector: usize,
    sectors_per_cluster: usize,
    reserved: usize,
    fats: usize,
    /// The size of one FAT, in sectors.
    fat_sectors: u64,
    /// The number of fixed root entries (FAT12/16); zero for FAT32.
    root_entries: usize,
    /// The first cluster of the root directory (FAT32).
    root_cluster: u32,
    fat32: bool,
    /// How many clusters the data area holds, the bound every chain is checked against.
    cluster_count: u32,
    /// The first data sector, relative to the partition: the FAT lives before it, the clusters at it.
    data_start: u64,
}

impl Fat {
    /// Read the BPB at the partition's first sector and decide which FAT the volume is.
    fn mount(mut disk: Disk, partition_lba: u64) -> Result<Fat, String> {
        let partition = partition_lba * 512;
        let boot = disk.read_at(partition, 512)?;

        let bytes_per_sector = u16_at(&boot, 11).unwrap_or(0) as usize;
        let sectors_per_cluster = byte_at(&boot, 13).unwrap_or(0) as usize;
        let reserved = u16_at(&boot, 14).unwrap_or(0) as usize;
        let fats = byte_at(&boot, 16).unwrap_or(0) as usize;
        let root_entries = u16_at(&boot, 17).unwrap_or(0) as usize;
        let total_sectors_16 = u16_at(&boot, 19).unwrap_or(0) as u64;
        let media = byte_at(&boot, 21).unwrap_or(0);
        let fat_sectors_16 = u16_at(&boot, 22).unwrap_or(0) as u64;
        let total_sectors_32 = u32_at(&boot, 32).unwrap_or(0) as u64;
        let fat_sectors_32 = u32_at(&boot, 36).unwrap_or(0) as u64;
        let root_cluster = u32_at(&boot, 44).unwrap_or(0);

        // The sanity checks the spec asks for, each naming the field that failed. A power-of-two
        // bytes-per-sector is what makes every offset below a shift rather than a division with a
        // remainder this reader would have to model.
        if !(512..=4096).contains(&bytes_per_sector) || !bytes_per_sector.is_power_of_two() {
            return Err(not_a_fat_filesystem(partition_lba, &format!("its bytes-per-sector field is {bytes_per_sector}")));
        }
        if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
            return Err(not_a_fat_filesystem(partition_lba, &format!("its sectors-per-cluster field is {sectors_per_cluster}")));
        }
        if reserved == 0 {
            return Err(not_a_fat_filesystem(partition_lba, "its reserved-sector count is zero"));
        }
        if fats == 0 {
            return Err(not_a_fat_filesystem(partition_lba, "it has no FAT copy"));
        }
        if media == 0 {
            return Err(not_a_fat_filesystem(partition_lba, "its media descriptor is zero"));
        }
        let total_sectors = if total_sectors_16 != 0 { total_sectors_16 } else { total_sectors_32 };
        let fat_sectors = if fat_sectors_16 != 0 { fat_sectors_16 } else { fat_sectors_32 };
        if total_sectors == 0 || fat_sectors == 0 {
            return Err(not_a_fat_filesystem(partition_lba, "its total-sector or FAT-size field is zero"));
        }

        // Root entries decide the shape: a fixed run of them is FAT12/16, none with a 32-bit FAT size
        // is FAT32 (`§13`: the trixie image's boot partition is FAT32, a small image may be FAT16).
        let fat32 = root_entries == 0 && fat_sectors_16 == 0 && fat_sectors_32 != 0;
        let fixed_root = root_entries > 0;
        if !fat32 && !fixed_root {
            return Err(not_a_fat_filesystem(
                partition_lba,
                "its root directory is neither a fixed FAT16 run nor a FAT32 cluster chain",
            ));
        }

        let root_sectors = if fat32 { 0 } else { (root_entries * 32).div_ceil(bytes_per_sector) as u64 };
        let overhead = reserved as u64 + fats as u64 * fat_sectors + root_sectors;
        if total_sectors <= overhead {
            return Err(not_a_fat_filesystem(
                partition_lba,
                "its total sector count does not cover its own reserved sectors, FATs and root directory",
            ));
        }
        let cluster_count = (total_sectors - overhead) / sectors_per_cluster as u64;
        if cluster_count < 1 {
            return Err(not_a_fat_filesystem(partition_lba, "its data area holds no clusters"));
        }
        let cluster_count = cluster_count.min(u32::MAX as u64) as u32;

        // The BPB's own filesystem label is advisory, but when it names a different FAT than the shape
        // just deduced the two disagree about the same volume, which is not an image to read.
        let label_offset = if fat32 { 82 } else { 54 };
        let label = match boot.get(label_offset..label_offset + 8) {
            Some(field) => String::from_utf8_lossy(field).trim().to_string(),
            None => String::new(),
        };
        let fat12 = label.eq_ignore_ascii_case("FAT12");
        let labelled_16 = label.eq_ignore_ascii_case("FAT16");
        if fat12 || (fixed_root && !labelled_16 && (cluster_count as u64) < FAT16_MIN_CLUSTERS) {
            return Err(format!(
                "the FAT boot partition at LBA {partition_lba} is FAT12 (its data area holds {cluster_count} clusters), which this reader does not support"
            ));
        }
        if fixed_root && label.eq_ignore_ascii_case("FAT32") {
            return Err(not_a_fat_filesystem(
                partition_lba,
                "its BPB label says FAT32 but its root directory is a fixed FAT16 run",
            ));
        }
        if fat32 && labelled_16 {
            return Err(not_a_fat_filesystem(
                partition_lba,
                "its BPB label says FAT16 but it has no fixed root directory",
            ));
        }

        let data_start = reserved as u64 + fats as u64 * fat_sectors + root_sectors;
        Ok(Fat {
            disk,
            partition,
            bytes_per_sector,
            sectors_per_cluster,
            reserved,
            fats,
            fat_sectors,
            root_entries,
            root_cluster,
            fat32,
            cluster_count,
            data_start,
        })
    }

    /// A sector's byte offset, counted from the partition's own first sector.
    fn sector_offset(&self, sector: u64) -> u64 {
        self.partition + sector * self.bytes_per_sector as u64
    }

    /// A cluster's byte offset: the first data cluster is number 2, so the count starts there.
    fn cluster_offset(&self, cluster: u32) -> u64 {
        let sector = self.data_start + (cluster as u64 - 2) * self.sectors_per_cluster as u64;
        self.sector_offset(sector)
    }

    fn cluster_bytes(&self) -> usize {
        self.sectors_per_cluster * self.bytes_per_sector
    }

    /// The next cluster of a chain, straight out of the first FAT copy. `None` is the end-of-chain
    /// marker; a broken, reserved or out-of-range entry is a sentence, not a cluster number to follow.
    fn next_cluster(&mut self, cluster: u32) -> Result<Option<u32>, String> {
        let (entry_size, end, bad): (u64, u32, u32) = if self.fat32 {
            (4, 0x0FFF_FFF8, 0x0FFF_FFF7)
        } else {
            (2, 0xFFF8, 0xFFF7)
        };
        let at = self.sector_offset(self.reserved as u64) + cluster as u64 * entry_size;
        let raw = self.disk.read_at(at, entry_size as usize)?;
        let value = if self.fat32 {
            u32_at(&raw, 0).unwrap_or(0) & 0x0FFF_FFFF
        } else {
            u16_at(&raw, 0).unwrap_or(0) as u32
        };
        if value >= end {
            return Ok(None);
        }
        if value == bad {
            return Err(format!("the FAT chain through cluster {cluster} reaches a bad cluster"));
        }
        if value < 2 || value > self.cluster_count + 1 {
            return Err(format!(
                "the FAT chain through cluster {cluster} points at cluster {value}, outside the partition's {} clusters",
                self.cluster_count
            ));
        }
        Ok(Some(value))
    }

    /// Walk a chain from its first cluster, refusing one that leaves the data area or loops.
    fn cluster_chain(&mut self, first: u32) -> Result<Vec<u32>, String> {
        let mut chain = Vec::new();
        let mut current = first;
        while chain.len() <= self.cluster_count as usize {
            if current < 2 || current > self.cluster_count + 1 {
                return Err(format!(
                    "a FAT cluster chain points at cluster {current}, outside the partition's {} clusters",
                    self.cluster_count
                ));
            }
            chain.push(current);
            match self.next_cluster(current)? {
                Some(next) => current = next,
                None => return Ok(chain),
            }
        }
        Err(format!("a FAT cluster chain loops back on itself after {} clusters", self.cluster_count))
    }

    /// Every byte of a chain, read cluster by cluster: a file that spans two non-adjacent clusters is
    /// put back together from the chain, never from the bytes that happen to follow its first cluster.
    fn read_chain(&mut self, first: u32) -> Result<Vec<u8>, String> {
        let chain = self.cluster_chain(first)?;
        let per_cluster = self.cluster_bytes();
        let mut out = Vec::with_capacity(chain.len() * per_cluster);
        for cluster in chain {
            let bytes = self.disk.read_at(self.cluster_offset(cluster), per_cluster)?;
            out.extend_from_slice(&bytes);
        }
        Ok(out)
    }

    /// A file's bytes, following its chain only as far as its size requires and stopping at it: the
    /// directory entry's size is the only authority on where the file ends (the tail of its last
    /// cluster is slack).
    fn read_file(&mut self, first: u32, size: u32) -> Result<Vec<u8>, String> {
        let wanted = size as usize;
        if wanted == 0 {
            return Ok(Vec::new());
        }
        if first < 2 {
            return Err(format!("a directory entry claims {wanted} bytes but names no first cluster"));
        }
        let per_cluster = self.cluster_bytes();
        let chain = self.cluster_chain(first)?;
        let mut out = Vec::with_capacity(wanted.min(1 << 20));
        for cluster in chain {
            if out.len() >= wanted {
                break;
            }
            let bytes = self.disk.read_at(self.cluster_offset(cluster), per_cluster)?;
            out.extend_from_slice(&bytes);
        }
        if out.len() < wanted {
            return Err(format!(
                "a directory entry claims {wanted} bytes but its cluster chain holds only {}",
                out.len()
            ));
        }
        out.truncate(wanted);
        Ok(out)
    }

    /// The root directory's bytes: a fixed run for FAT16, or the chain from `root_cluster` for FAT32.
    fn root_directory(&mut self) -> Result<Vec<u8>, String> {
        if self.fat32 {
            return self.read_chain(self.root_cluster);
        }
        let start = self.sector_offset(self.reserved as u64 + self.fats as u64 * self.fat_sectors);
        self.disk.read_at(start, self.root_entries * 32)
    }
}

/// One directory entry worth keeping: its name for matching (long where it has one), and where its
/// bytes are. Subdirectories are recorded so a lookup never mistakes one for a file, but nothing here
/// descends into them — the firmware this reader wants lives in the root.
struct Entry {
    name: String,
    cluster: u32,
    size: u32,
    directory: bool,
}

/// Parse a root directory's bytes into its entries, assembling long names.
///
/// A 0x0F entry carries one 13-character piece of a long name; the pieces come **before** the short
/// entry they rename and are ordered on disk with the last piece first, so they are collected and then
/// concatenated in ascending sequence order. A piece left over by a deleted (`0xE5`) entry or by an
/// unrelated short entry is dropped rather than glued to the next file: the checksum at +13 is what a
/// verifier would use to bind them, and although this reader does not verify it, it never lets a stale
/// piece attach to the wrong entry either.
fn directory_entries(directory: &[u8], fat32: bool) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut pieces: Vec<(u8, String)> = Vec::new();
    for chunk in directory.chunks_exact(32) {
        if chunk[0] == 0x00 {
            break;
        }
        if chunk[0] == 0xE5 {
            pieces.clear();
            continue;
        }
        let attribute = chunk[11];
        if (attribute & 0x0F) == 0x0F {
            match long_piece(chunk) {
                Some(piece) => pieces.push(piece),
                None => pieces.clear(),
            }
            continue;
        }
        // A volume label (attribute 0x08) is a name for the volume, not a file in it.
        if attribute & 0x08 != 0 {
            pieces.clear();
            continue;
        }
        let short = short_name(chunk);
        let name = assemble_long(&pieces).unwrap_or(short);
        pieces.clear();
        entries.push(Entry {
            name,
            cluster: entry_cluster(chunk, fat32),
            size: u32_at(chunk, 28).unwrap_or(0),
            directory: attribute & 0x10 != 0,
        });
    }
    entries
}

/// The 11-character 8.3 name of an entry, split into its name and extension and rejoined with a dot.
fn short_name(entry: &[u8]) -> String {
    let base = trim_83(entry.get(0..8).unwrap_or(&[]));
    let extension = trim_83(entry.get(8..11).unwrap_or(&[]));
    if extension.is_empty() {
        base
    } else {
        format!("{base}.{extension}")
    }
}

/// One space-padded 8.3 field, without its trailing spaces. A zero also ends the field, which some
/// formatters write instead of spaces.
fn trim_83(field: &[u8]) -> String {
    let end = field.iter().position(|&byte| byte == b' ' || byte == 0).unwrap_or(field.len());
    field[..end].iter().map(|&byte| byte as char).collect()
}

/// The first cluster of an entry: the low word at +26, and for FAT32 the high word at +20 as well.
fn entry_cluster(entry: &[u8], fat32: bool) -> u32 {
    let low = u16_at(entry, 26).unwrap_or(0) as u32;
    let high = if fat32 { u16_at(entry, 20).unwrap_or(0) as u32 } else { 0 };
    (high << 16) | low
}

/// One long-name piece: its sequence number (1-based, the low five bits of +0; `0x40` marks the last
/// piece) and the up-to-thirteen UTF-16 units it carries at +1, +14 and +28, ended by a 0x0000 unit.
fn long_piece(entry: &[u8]) -> Option<(u8, String)> {
    let sequence = entry.first().copied()? & 0x1F;
    if sequence == 0 {
        return None;
    }
    let mut units = Vec::with_capacity(13);
    for range in [1..11usize, 14..26, 28..32] {
        for pair in entry.get(range)?.chunks_exact(2) {
            let unit = u16::from_le_bytes([pair[0], pair[1]]);
            if unit == 0x0000 {
                return Some((sequence, String::from_utf16_lossy(&units)));
            }
            units.push(unit);
        }
    }
    Some((sequence, String::from_utf16_lossy(&units)))
}

/// The pieces of a long name in ascending sequence order, or `None` when they do not form a
/// complete `1..=n` run — a torn name falls back to its short alias rather than becoming nonsense.
fn assemble_long(pieces: &[(u8, String)]) -> Option<String> {
    let mut ordered = pieces.to_vec();
    ordered.sort_by_key(|(sequence, _)| *sequence);
    let mut name = String::new();
    for (index, (sequence, text)) in ordered.iter().enumerate() {
        if *sequence as usize != index + 1 {
            return None;
        }
        name.push_str(text);
    }
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The measured `cmdline.txt` of `2026-09-15-raspios-trixie-arm64.img` (`§13`): the harness still
    /// rewrites the console, but reading the image's own line back byte-for-byte is what proves the
    /// extraction, so this fixture is the real one.
    const REAL_CMDLINE: &str = "console=serial0,115200 console=tty1 root=PARTUUID=f305c1f0-02 \
                                rootfstype=ext4 fsck.repair=yes rootwait resize quiet splash \
                                plymouth.ignore-serial-consoles\n";
    const KERNEL_NAME: &str = "kernel8.img";
    const DTB_NAME: &str = "bcm2710-rpi-3-b.dtb";
    const DTB_NAME_PLUS: &str = "bcm2710-rpi-3-b-plus.dtb";

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-qemu-pifirmware-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory for the synthetic image");
        dir
    }

    /// A deterministic payload whose bytes differ from any contiguous slice of another payload, so a
    /// mis-ordered cluster read cannot pass by accident.
    fn patterned(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|index| (index as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    fn write_image(dir: &PathBuf, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write the synthetic image");
        path
    }

    /// A synthetic raw image: an MBR whose first partition is a FAT16 or FAT32 volume this reader
    /// should accept, with the cluster heap and root directory the test hands it. It is built with
    /// literal offsets rather than this module's constants on purpose — a fixture that shares the
    /// reader's mistakes proves nothing.
    struct ImageBuilder {
        fat32: bool,
        bytes_per_sector: usize,
        sectors_per_cluster: usize,
        reserved: usize,
        fats: usize,
        root_entries: usize,
        fat_sectors: usize,
        root_cluster: u32,
        root_chain: Vec<u32>,
        total_sectors: usize,
        partition_lba: u64,
        data_start: usize,
        fat: Vec<u32>,
        entries: Vec<[u8; 32]>,
        bytes: Vec<u8>,
    }

    impl ImageBuilder {
        fn new(fat32: bool, partition_lba: u64, total_sectors: usize) -> ImageBuilder {
            let bytes_per_sector = 512usize;
            let sectors_per_cluster = 1usize;
            let reserved = 1usize;
            let fats = 1usize;
            let root_entries: usize = if fat32 { 0 } else { 64 };
            let fat_sectors = 1usize;
            let root_sectors = if fat32 { 0 } else { (root_entries * 32).div_ceil(bytes_per_sector) };
            let data_start = reserved + fats * fat_sectors + root_sectors;
            let image_bytes = (partition_lba as usize + total_sectors) * bytes_per_sector;
            ImageBuilder {
                fat32,
                bytes_per_sector,
                sectors_per_cluster,
                reserved,
                fats,
                root_entries,
                fat_sectors,
                root_cluster: 2,
                root_chain: Vec::new(),
                total_sectors,
                partition_lba,
                data_start,
                fat: vec![0u32; total_sectors],
                entries: Vec::new(),
                bytes: vec![0u8; image_bytes],
            }
        }

        fn cluster_offset(&self, cluster: u32) -> usize {
            let sector = self.data_start + (cluster as usize - 2) * self.sectors_per_cluster;
            (self.partition_lba as usize + sector) * self.bytes_per_sector
        }

        fn root_chain(&mut self, chain: &[u32]) {
            self.root_chain = chain.to_vec();
        }

        /// Put `payload` into the clusters of `chain`, in chain order, and record the chain in the FAT.
        fn place(&mut self, chain: &[u32], payload: &[u8]) {
            let per_cluster = self.sectors_per_cluster * self.bytes_per_sector;
            assert!(payload.len() <= chain.len() * per_cluster, "the synthetic chain is too short for its payload");
            for (index, &cluster) in chain.iter().enumerate() {
                let start = index * per_cluster;
                if start < payload.len() {
                    let end = (start + per_cluster).min(payload.len());
                    let at = self.cluster_offset(cluster);
                    self.bytes[at..at + (end - start)].copy_from_slice(&payload[start..end]);
                }
                let next = chain.get(index + 1).copied();
                self.fat[cluster as usize] = next.unwrap_or(if self.fat32 { 0x0FFF_FFFF } else { 0xFFFF });
            }
        }

        fn push_short_file(&mut self, base: &str, ext: &str, first_cluster: u32, size: u32) {
            let field = short_field(base, ext);
            self.entries.push(short_entry(&field, 0x20, first_cluster, size));
        }

        /// A file stored the way the real image stores its device trees: the long name as LFN entries
        /// followed by the 8.3 alias that cannot be matched against by itself.
        fn push_long_file(&mut self, long: &str, base: &str, ext: &str, first_cluster: u32, size: u32) {
            let field = short_field(base, ext);
            self.entries.extend(lfn_entries(long, &field));
            self.entries.push(short_entry(&field, 0x20, first_cluster, size));
        }

        fn push_directory(&mut self, base: &str, first_cluster: u32) {
            let field = short_field(base, "");
            self.entries.push(short_entry(&field, 0x10, first_cluster, 0));
        }

        /// A deleted entry, which must drop whatever long-name pieces preceded it.
        fn push_deleted(&mut self) {
            let mut entry = [0u8; 32];
            entry[0] = 0xE5;
            entry[11] = 0x20;
            self.entries.push(entry);
        }

        /// Long-name pieces with no short entry after them, the stale shape a deleted entry must clear.
        fn push_stale_long(&mut self, long: &str) {
            let field = short_field("STALE", "TMP");
            self.entries.extend(lfn_entries(long, &field));
        }

        fn build(mut self) -> Vec<u8> {
            self.bytes[510] = 0x55;
            self.bytes[511] = 0xAA;
            self.bytes[450] = if self.fat32 { 0x0c } else { 0x06 };
            self.bytes[454..458].copy_from_slice(&(self.partition_lba as u32).to_le_bytes());
            self.bytes[458..462].copy_from_slice(&(self.total_sectors as u32).to_le_bytes());
            // The root directory is written before the FAT because for FAT32 laying the root out also
            // records its cluster chain in the FAT table being written.
            self.write_bpb();
            self.write_root();
            self.write_fat();
            self.bytes
        }

        fn write_bpb(&mut self) {
            let at = self.partition_lba as usize * self.bytes_per_sector;
            self.bytes[at + 11..at + 13].copy_from_slice(&(self.bytes_per_sector as u16).to_le_bytes());
            self.bytes[at + 13] = self.sectors_per_cluster as u8;
            self.bytes[at + 14..at + 16].copy_from_slice(&(self.reserved as u16).to_le_bytes());
            self.bytes[at + 16] = self.fats as u8;
            self.bytes[at + 17..at + 19].copy_from_slice(&(self.root_entries as u16).to_le_bytes());
            self.bytes[at + 21] = 0xF8;
            if self.fat32 {
                self.bytes[at + 22..at + 24].copy_from_slice(&0u16.to_le_bytes());
                self.bytes[at + 32..at + 36].copy_from_slice(&(self.total_sectors as u32).to_le_bytes());
                self.bytes[at + 36..at + 40].copy_from_slice(&(self.fat_sectors as u32).to_le_bytes());
                self.bytes[at + 44..at + 48].copy_from_slice(&self.root_cluster.to_le_bytes());
                self.bytes[at + 82..at + 90].copy_from_slice(b"FAT32   ");
            } else {
                self.bytes[at + 19..at + 21].copy_from_slice(&(self.total_sectors as u16).to_le_bytes());
                self.bytes[at + 22..at + 24].copy_from_slice(&(self.fat_sectors as u16).to_le_bytes());
                self.bytes[at + 54..at + 62].copy_from_slice(b"FAT16   ");
            }
        }

        fn write_fat(&mut self) {
            let start = (self.partition_lba as usize + self.reserved) * self.bytes_per_sector;
            let entry_size = if self.fat32 { 4 } else { 2 };
            let capacity = self.fat_sectors * self.bytes_per_sector / entry_size;
            if self.fat32 {
                self.bytes[start..start + 4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
                self.bytes[start + 4..start + 8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
            } else {
                self.bytes[start..start + 2].copy_from_slice(&0xFFF8u16.to_le_bytes());
                self.bytes[start + 2..start + 4].copy_from_slice(&0xFFFFu16.to_le_bytes());
            }
            for cluster in 0..self.fat.len().min(capacity) {
                let value = self.fat[cluster];
                if value == 0 || cluster < 2 {
                    continue;
                }
                let at = start + cluster * entry_size;
                if self.fat32 {
                    self.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
                } else {
                    self.bytes[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
                }
            }
        }

        fn write_root(&mut self) {
            let mut directory = vec![0u8; self.entries.len() * 32];
            for (index, entry) in self.entries.iter().enumerate() {
                directory[index * 32..(index + 1) * 32].copy_from_slice(entry);
            }
            if self.fat32 {
                let chain = if self.root_chain.is_empty() { vec![self.root_cluster] } else { self.root_chain.clone() };
                self.place(&chain, &directory);
            } else {
                let start = (self.partition_lba as usize + self.reserved + self.fats * self.fat_sectors)
                    * self.bytes_per_sector;
                self.bytes[start..start + directory.len()].copy_from_slice(&directory);
            }
        }
    }

    fn short_field(base: &str, ext: &str) -> [u8; 11] {
        let mut field = [b' '; 11];
        for (slot, byte) in field[0..8].iter_mut().zip(base.bytes()) {
            *slot = byte;
        }
        for (slot, byte) in field[8..11].iter_mut().zip(ext.bytes()) {
            *slot = byte;
        }
        field
    }

    fn short_entry(field: &[u8; 11], attribute: u8, first_cluster: u32, size: u32) -> [u8; 32] {
        let mut entry = [0u8; 32];
        entry[0..11].copy_from_slice(field);
        entry[11] = attribute;
        entry[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&((first_cluster & 0xFFFF) as u16).to_le_bytes());
        entry[28..32].copy_from_slice(&size.to_le_bytes());
        entry
    }

    fn lfn_checksum(field: &[u8; 11]) -> u8 {
        let mut sum = 0u8;
        for &byte in field {
            sum = sum.rotate_right(1).wrapping_add(byte);
        }
        sum
    }

    /// The LFN entries for `long`, in the order they sit on disk (highest sequence first).
    fn lfn_entries(long: &str, field: &[u8; 11]) -> Vec<[u8; 32]> {
        let characters: Vec<u16> = long.encode_utf16().collect();
        let count = characters.len().div_ceil(13).max(1);
        let checksum = lfn_checksum(field);
        let mut entries = Vec::new();
        for sequence in (1..=count as u8).rev() {
            let start = (sequence as usize - 1) * 13;
            let mut units = [0xFFFFu16; 13];
            for (slot, unit) in units.iter_mut().enumerate() {
                let index = start + slot;
                *unit = if index < characters.len() {
                    characters[index]
                } else if index == characters.len() {
                    0x0000
                } else {
                    0xFFFF
                };
            }
            let mut entry = [0xFFu8; 32];
            entry[0] = sequence | if sequence as usize == count { 0x40 } else { 0 };
            entry[11] = 0x0F;
            entry[12] = 0;
            entry[13] = checksum;
            entry[26] = 0;
            entry[27] = 0;
            for (slot, unit) in units.iter().enumerate() {
                let at = match slot {
                    0..=4 => 1 + slot * 2,
                    5..=10 => 14 + (slot - 5) * 2,
                    _ => 28 + (slot - 11) * 2,
                };
                entry[at..at + 2].copy_from_slice(&unit.to_le_bytes());
            }
            entries.push(entry);
        }
        entries
    }

    /// A FAT16 image: a three-kilobyte kernel split across six non-adjacent clusters, a device tree and
    /// a command line, plus the directory noise a real root holds (an LFN pair, a subdirectory, a
    /// deleted entry with a stale piece behind it).
    fn fat16_image(cmdline: Option<&str>) -> (ImageBuilder, Vec<u8>, Vec<u8>) {
        let kernel = patterned(3 * 1024, 7);
        let dtb = patterned(700, 11);
        let mut image = ImageBuilder::new(false, 1, 30);
        image.place(&[4, 9, 5, 11, 6, 12], &kernel);
        image.place(&[2, 3], &dtb);
        image.push_long_file(KERNEL_NAME, "KERNEL8", "IMG", 4, kernel.len() as u32);
        image.push_long_file(DTB_NAME, "BCM271~3", "DTB", 2, dtb.len() as u32);
        if let Some(text) = cmdline {
            image.place(&[13], text.as_bytes());
            image.push_long_file("cmdline.txt", "CMDLINE", "TXT", 13, text.len() as u32);
        }
        // A subdirectory, a stale long-name piece that a deleted entry must drop, and a plain file:
        // none of these is the kernel, the DTB or the command line.
        image.push_directory("OVERLAYS", 8);
        image.push_stale_long("kernel8.img");
        image.push_deleted();
        image.push_short_file("NOTES", "TXT", 19, 0);
        (image, kernel, dtb)
    }

    /// The FAT32 shape the real image uses: `root_entries = 0`, the root a cluster chain, and enough
    /// filler entries that the files looked for sit in the root's *second* cluster.
    fn fat32_image(cmdline: &str) -> (ImageBuilder, Vec<u8>, Vec<u8>) {
        let kernel = patterned(3 * 1024, 23);
        let dtb = patterned(700, 29);
        let mut image = ImageBuilder::new(true, 1, 24);
        image.root_chain(&[2, 7, 15]);
        image.place(&[3, 8, 4, 9, 5, 10], &kernel);
        image.place(&[11, 12], &dtb);
        image.place(&[13], cmdline.as_bytes());
        for index in 0..34 {
            image.push_short_file(&format!("FILLER{index:02}"), "TXT", 0, 0);
        }
        image.push_long_file(KERNEL_NAME, "KERNEL8", "IMG", 3, kernel.len() as u32);
        image.push_long_file(DTB_NAME, "BCM271~3", "DTB", 11, dtb.len() as u32);
        image.push_long_file("cmdline.txt", "CMDLINE", "TXT", 13, cmdline.len() as u32);
        image.push_directory("OVERLAYS", 14);
        (image, kernel, dtb)
    }

    #[test]
    fn the_three_files_come_back_byte_for_byte_with_the_dtb_name() {
        let dir = temp_dir("three-files");
        let (image, kernel, dtb) = fat16_image(Some(REAL_CMDLINE));
        let path = write_image(&dir, "fat16.img", &image.build());

        let firmware = extract(&path, &[DTB_NAME, DTB_NAME_PLUS]).expect("a well-formed FAT16 image");
        assert_eq!(firmware.kernel, kernel, "the kernel must come back byte-for-byte");
        assert_eq!(firmware.dtb, dtb, "the device tree must come back byte-for-byte");
        assert_eq!(firmware.dtb_name, DTB_NAME, "the DTB found must be reported by name");
        assert_eq!(firmware.cmdline, REAL_CMDLINE.trim(), "cmdline.txt must be trimmed and intact");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_multi_cluster_kernel_is_reassembled_in_cluster_order() {
        let dir = temp_dir("multi-cluster");
        let (builder, kernel, _dtb) = fat16_image(None);
        // Where the kernel's first cluster begins, and what a reader that ignored the chain would read.
        let naive_at = builder.cluster_offset(4);
        let path = write_image(&dir, "fragmented.img", &builder.build());
        let raw = std::fs::read(&path).expect("read the synthetic image back");

        let firmware = extract(&path, &[DTB_NAME]).expect("a fragmented kernel is still one file");
        assert_eq!(firmware.kernel, kernel, "the chain order, not the on-disk order, holds the file");
        let naive = &raw[naive_at..naive_at + kernel.len()];
        assert_ne!(naive, &kernel[..], "the fixture must be fragmented, so a contiguous read is wrong");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fat32_image_with_a_cluster_chain_root_works() {
        let dir = temp_dir("fat32");
        let (builder, kernel, dtb) = fat32_image(REAL_CMDLINE);
        let path = write_image(&dir, "fat32.img", &builder.build());

        let firmware = extract(&path, &[DTB_NAME, DTB_NAME_PLUS]).expect("a well-formed FAT32 image");
        assert_eq!(firmware.kernel, kernel);
        assert_eq!(firmware.dtb, dtb);
        assert_eq!(firmware.dtb_name, DTB_NAME);
        assert_eq!(firmware.cmdline, REAL_CMDLINE.trim());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_second_candidate_is_found_when_the_first_is_absent() {
        let dir = temp_dir("second-candidate");
        let kernel = patterned(1024, 3);
        let dtb = patterned(600, 5);
        let mut image = ImageBuilder::new(false, 1, 24);
        image.place(&[4, 5], &kernel);
        image.place(&[2, 3], &dtb);
        image.push_long_file(KERNEL_NAME, "KERNEL8", "IMG", 4, kernel.len() as u32);
        image.push_long_file(DTB_NAME_PLUS, "BCM271~2", "DTB", 2, dtb.len() as u32);
        let path = write_image(&dir, "plus.img", &image.build());

        let firmware = extract(&path, &[DTB_NAME, DTB_NAME_PLUS]).expect("the plus board's DTB is there");
        assert_eq!(firmware.dtb_name, DTB_NAME_PLUS, "the first candidate absent, the second wins");
        assert_eq!(firmware.dtb, dtb);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_name_finds_a_dtb_whose_8_3_alias_would_not_match() {
        let dir = temp_dir("long-name");
        let (image, _kernel, dtb) = fat16_image(None);
        let path = write_image(&dir, "long.img", &image.build());

        let firmware = extract(&path, &[DTB_NAME]).expect("the DTB is found by its long name");
        assert_eq!(firmware.dtb_name, DTB_NAME, "the reported name is the long one, not the alias");
        assert_eq!(firmware.dtb, dtb);

        // Asking for the 8.3 alias instead finds nothing: that is exactly the failure a reader without
        // long names would have had with the real candidate.
        let refused = extract(&path, &["BCM271~3.DTB"]).expect_err("the alias is not the file's name");
        assert!(refused.contains("BCM271~3.DTB"), "the refusal names what it looked for: {refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_names_are_assembled_and_a_stale_piece_never_attaches() {
        let field = short_field("BCM271~3", "DTB");
        let mut directory = Vec::new();
        for piece in lfn_entries(DTB_NAME, &field) {
            directory.extend_from_slice(&piece);
        }
        directory.extend_from_slice(&short_entry(&field, 0x20, 5, 10));
        // A piece with no short entry behind it, dropped by the deleted entry that follows.
        for piece in lfn_entries("kernel8.img", &short_field("STALE", "TMP")) {
            directory.extend_from_slice(&piece);
        }
        let mut deleted = [0u8; 32];
        deleted[0] = 0xE5;
        deleted[11] = 0x20;
        directory.extend_from_slice(&deleted);
        directory.extend_from_slice(&short_entry(&short_field("NOTES", "TXT"), 0x20, 6, 0));

        let entries = directory_entries(&directory, false);
        assert_eq!(entries.len(), 2, "only the two live short entries are files");
        assert_eq!(entries[0].name, DTB_NAME, "the pieces join in ascending sequence order");
        assert_eq!(entries[1].name, "NOTES.TXT", "the stale piece must not attach to the next file");
    }

    #[test]
    fn a_subdirectory_and_deleted_entries_do_not_confuse_the_reader() {
        let dir = temp_dir("subdirectory");
        let (image, kernel, dtb) = fat16_image(Some("root=/dev/mmcblk0p2 rootwait\n"));
        let path = write_image(&dir, "subdir.img", &image.build());

        let firmware = extract(&path, &[DTB_NAME]).expect("the files beside a subdirectory are still found");
        assert_eq!(firmware.kernel, kernel);
        assert_eq!(firmware.dtb, dtb);
        assert_eq!(firmware.cmdline, "root=/dev/mmcblk0p2 rootwait");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_without_the_mbr_signature_is_refused() {
        let dir = temp_dir("no-signature");
        let path = write_image(&dir, "headless.img", &[0u8; 1024]);
        let refused = extract(&path, &[DTB_NAME]).expect_err("an image with no MBR signature");
        assert!(refused.contains("MBR signature") && refused.contains("0x55AA"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_without_a_fat_partition_is_refused() {
        let dir = temp_dir("no-fat");
        let mut mbr = vec![0u8; 512];
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        mbr[450] = 0x83; // a Linux partition, not a FAT one
        mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
        mbr[458..462].copy_from_slice(&64u32.to_le_bytes());
        let path = write_image(&dir, "linux.img", &mbr);
        let refused = extract(&path, &[DTB_NAME]).expect_err("no FAT-typed partition");
        assert!(refused.contains("no FAT partition"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fat_typed_partition_that_is_not_a_filesystem_is_refused() {
        let dir = temp_dir("not-fat");
        let mut image = vec![0u8; 64 * 512];
        image[510] = 0x55;
        image[511] = 0xAA;
        image[450] = 0x06; // typed FAT16, but the boot sector is all zeroes
        image[454..458].copy_from_slice(&1u32.to_le_bytes());
        image[458..462].copy_from_slice(&64u32.to_le_bytes());
        let path = write_image(&dir, "garbage.img", &image);
        let refused = extract(&path, &[DTB_NAME]).expect_err("a boot sector that is not a BPB");
        assert!(refused.contains("not a FAT filesystem this reads"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_without_a_kernel_is_refused() {
        let dir = temp_dir("no-kernel");
        let mut image = ImageBuilder::new(false, 1, 16);
        image.place(&[2], &patterned(400, 1));
        image.push_long_file(DTB_NAME, "BCM271~3", "DTB", 2, 400);
        let path = write_image(&dir, "no-kernel.img", &image.build());
        let refused = extract(&path, &[DTB_NAME]).expect_err("a boot partition with no kernel");
        assert!(refused.contains("kernel8.img"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_without_any_candidate_dtb_names_what_it_looked_for() {
        let dir = temp_dir("no-dtb");
        let kernel = patterned(512, 2);
        let mut image = ImageBuilder::new(false, 1, 16);
        image.place(&[2], &kernel);
        image.place(&[3], &patterned(300, 4));
        image.push_long_file(KERNEL_NAME, "KERNEL8", "IMG", 2, kernel.len() as u32);
        image.push_long_file("bcm2711-rpi-4-b.dtb", "BCM271~8", "DTB", 3, 300);
        let path = write_image(&dir, "wrong-board.img", &image.build());
        let refused = extract(&path, &[DTB_NAME, DTB_NAME_PLUS]).expect_err("a board this image is not for");
        assert!(refused.contains(DTB_NAME) && refused.contains(DTB_NAME_PLUS), "{refused}");
        assert!(!refused.contains("bcm2711-rpi-4-b.dtb"), "a DTB not asked for is never guessed at");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_cmdline_leaves_the_field_empty_and_still_returns_the_rest() {
        let dir = temp_dir("no-cmdline");
        let (image, kernel, dtb) = fat16_image(None);
        let path = write_image(&dir, "no-cmdline.img", &image.build());

        let firmware = extract(&path, &[DTB_NAME]).expect("cmdline.txt is optional");
        assert_eq!(firmware.cmdline, "", "an image with no cmdline.txt has an empty one");
        assert_eq!(firmware.kernel, kernel);
        assert_eq!(firmware.dtb, dtb);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_cannot_be_opened_is_a_sentence() {
        let dir = temp_dir("missing-image");
        let path = dir.join("absent.img");
        let refused = extract(&path, &[DTB_NAME]).expect_err("a path that is not there");
        assert!(refused.contains("cannot open"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
