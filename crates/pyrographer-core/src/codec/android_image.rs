//! What an Android image file is, read from its first bytes, and which partitions
//! it belongs in.
//!
//! The most common way to break a phone with fastboot is the right file sent to
//! the wrong partition. A boot image is written over `vbmeta`, or an update
//! package is written raw. Each image format begins with a magic of its own, so the
//! first few bytes say what a file is. A plan can then refuse a mismatch before
//! anything is sent. It is the Android counterpart of the check that refuses a Rockchip
//! firmware package written raw.
//!
//! | Kind | First bytes | Evidence |
//! |---|---|---|
//! | Boot or recovery image | `ANDROID!` | **\[DOC\]** AOSP `bootimg.h` |
//! | Vendor boot image | `VNDRBOOT` | **\[DOC\]** AOSP `bootimg.h` |
//! | vbmeta image | `AVB0` | **\[DOC\]** AOSP `libavb` |
//! | Sparse image | `3A FF 26 ED` | **\[DOC\]** AOSP `sparse_format.h` |
//! | Zip archive | `PK 03 04` | **\[DOC\]** the zip format |

use super::sparse;

/// How many bytes [`identify`] reads.
pub const IDENTIFY_LEN: usize = 8;

/// What an image file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    /// A boot or recovery image: a kernel and a ramdisk.
    Boot,
    /// A vendor boot image.
    VendorBoot,
    /// A vbmeta image: the signatures verified boot checks.
    Vbmeta,
    /// A sparse image, which a device expands as it writes.
    Sparse,
    /// A zip archive: an update package for sideload, or a factory archive.
    Zip,
    /// None of the above. Most partition images carry no magic at all.
    Unrecognized,
}

impl ImageKind {
    /// The kind's name, for a sentence about the file.
    pub fn name(self) -> &'static str {
        match self {
            ImageKind::Boot => "a boot image",
            ImageKind::VendorBoot => "a vendor boot image",
            ImageKind::Vbmeta => "a vbmeta image",
            ImageKind::Sparse => "a sparse image",
            ImageKind::Zip => "a zip archive",
            ImageKind::Unrecognized => "an image with no magic pyrographer recognizes",
        }
    }
}

/// Read what a file is from its first bytes.
///
/// `first` holds up to [`IDENTIFY_LEN`] bytes. A file shorter than a magic is
/// [`Unrecognized`](ImageKind::Unrecognized).
pub fn identify(first: &[u8]) -> ImageKind {
    if first.starts_with(b"ANDROID!") {
        ImageKind::Boot
    } else if first.starts_with(b"VNDRBOOT") {
        ImageKind::VendorBoot
    } else if first.starts_with(b"AVB0") {
        ImageKind::Vbmeta
    } else if sparse::is_sparse(first) {
        ImageKind::Sparse
    } else if first.starts_with(b"PK\x03\x04") {
        ImageKind::Zip
    } else {
        ImageKind::Unrecognized
    }
}

/// A partition's name without its slot suffix: `boot_b` is `boot`.
pub fn base_name(partition: &str) -> &str {
    partition
        .strip_suffix("_a")
        .or_else(|| partition.strip_suffix("_b"))
        .unwrap_or(partition)
}

/// The kind of image a partition holds, for the partitions whose contents have a
/// magic, or `None` for a partition this module knows nothing about.
pub fn expected(partition: &str) -> Option<ImageKind> {
    match base_name(partition) {
        "boot" | "recovery" | "init_boot" => Some(ImageKind::Boot),
        "vendor_boot" => Some(ImageKind::VendorBoot),
        name if name == "vbmeta" || name.starts_with("vbmeta_") => Some(ImageKind::Vbmeta),
        _ => None,
    }
}

/// Why writing a file of this kind to `partition` would be refused, or `None`.
///
/// A zip is refused everywhere, because it is a package and never a partition
/// image. An image whose magic names its kind is refused from a partition known
/// to hold another kind. A file with no magic is never refused here, because most
/// partition images have none.
pub fn refusal(partition: &str, kind: ImageKind) -> Option<String> {
    if kind == ImageKind::Zip {
        return Some(format!(
            "this file is a zip archive, and `{partition}` takes a partition image. A zip is an \
             update package, which recovery installs by sideload, or a factory archive of \
             several images. Neither is written to a partition whole"
        ));
    }
    let want = expected(partition)?;
    let recognized = !matches!(kind, ImageKind::Unrecognized | ImageKind::Sparse);
    (recognized && kind != want).then(|| {
        format!(
            "this file is {}, and `{partition}` holds {}. Written there, it would leave the \
             partition holding something the device cannot use",
            kind.name(),
            want.name()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_magic_names_its_kind() {
        assert_eq!(identify(b"ANDROID!\x00\x00"), ImageKind::Boot);
        assert_eq!(identify(b"VNDRBOOT"), ImageKind::VendorBoot);
        assert_eq!(identify(b"AVB0\x00\x00\x00\x01"), ImageKind::Vbmeta);
        assert_eq!(identify(&sparse::MAGIC), ImageKind::Sparse);
        assert_eq!(identify(b"PK\x03\x04\x14\x00"), ImageKind::Zip);
        assert_eq!(identify(b"\x00\x00\x00\x00"), ImageKind::Unrecognized);
        assert_eq!(identify(b"AND"), ImageKind::Unrecognized);
    }

    #[test]
    fn a_slot_suffix_does_not_change_what_a_partition_holds() {
        assert_eq!(base_name("boot_a"), "boot");
        assert_eq!(base_name("vendor_boot_b"), "vendor_boot");
        assert_eq!(base_name("recovery"), "recovery");
        assert_eq!(expected("boot_b"), Some(ImageKind::Boot));
        assert_eq!(expected("vbmeta_system_a"), Some(ImageKind::Vbmeta));
        assert_eq!(expected("system"), None);
    }

    /// A zip is never a partition image, wherever it is aimed.
    #[test]
    fn a_zip_is_refused_everywhere() {
        assert!(refusal("recovery", ImageKind::Zip).is_some());
        assert!(refusal("system", ImageKind::Zip).is_some());
    }

    /// A boot image over vbmeta, and vbmeta over boot, are both refused.
    #[test]
    fn an_image_aimed_at_a_partition_that_holds_another_kind_is_refused() {
        assert!(refusal("vbmeta", ImageKind::Boot).is_some());
        assert!(refusal("boot_a", ImageKind::Vbmeta).is_some());
        assert!(refusal("vendor_boot", ImageKind::Boot).is_some());
    }

    #[test]
    fn a_matching_or_unmarked_image_passes() {
        assert_eq!(refusal("recovery", ImageKind::Boot), None);
        assert_eq!(refusal("vbmeta", ImageKind::Vbmeta), None);
        assert_eq!(refusal("boot", ImageKind::Unrecognized), None);
        assert_eq!(refusal("system", ImageKind::Sparse), None);
        assert_eq!(refusal("system", ImageKind::Boot), None);
        assert_eq!(refusal("dtbo", ImageKind::Unrecognized), None);
    }
}
