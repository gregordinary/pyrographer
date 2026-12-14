//! The image list of a FIT, U-Boot's Flattened Image Tree.
//!
//! A FIT is a devicetree blob. Its `/images` node holds one child per image, such
//! as U-Boot, the trusted firmware and a devicetree. A FIT built with external data
//! keeps each image's bytes after the tree, and the image node says where with
//! `data-offset` and `data-size`. The offset counts from the end of the tree,
//! rounded up to four bytes. The tree is the Devicetree Specification's flattened
//! format, and the external data is U-Boot's FIT format **\[DOC\]**.
//!
//! [`read`] walks the tree's structure block and returns every image it names,
//! with the bytes each one occupies. A write plan reads it to say which images a
//! write covers. The firmware edk2-rk3576 builds keeps a board's saved UEFI
//! settings in an image named [`NVDATA`], at the end of its FIT
//! **\[COMMUNITY\]**. A write that reaches that image replaces them.
//!
//! Nothing here follows a pointer outside the bytes it is given. A tree that runs
//! past them yields the images read before the end, marked incomplete.

/// The devicetree magic, big-endian, at a FIT's first byte.
pub const MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];

/// The image edk2-rk3576 keeps a board's saved UEFI settings in. **\[COMMUNITY\]**
///
/// The firmware images ship it erased, and the board fills it on its first boot.
pub const NVDATA: &str = "nvdata";

/// The structure block's tokens, from the Devicetree Specification.
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;

/// The longest image name kept. A longer one is cut here.
const NAME_MAX: usize = 64;

/// The most images kept. A FIT holds a handful, and the cap bounds what a damaged
/// tree can make this allocate.
const IMAGES_MAX: usize = 256;

/// A FIT's image list, as its tree states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fit {
    /// The tree's size from its header: where external data begins, before
    /// rounding up to four bytes.
    pub total_size: u32,
    /// Each image the tree names, in the tree's order.
    pub images: Vec<Image>,
    /// Whether the walk reached the tree's end. A tree larger than the bytes read
    /// stops early, and the list holds the images before that point.
    pub complete: bool,
}

/// One image a FIT names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// The image node's name, with control characters replaced, as `uboot`.
    pub name: String,
    /// Where its bytes lie, or `None` where the tree does not say in a way this
    /// codec reads.
    pub data: Option<Extent>,
}

/// Where an image's bytes lie in a FIT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// The first byte, counted from the FIT's first byte.
    pub offset: u64,
    /// How many bytes, where the tree says.
    pub size: Option<u64>,
}

impl Fit {
    /// The image called `name`, if the tree names one.
    pub fn image(&self, name: &str) -> Option<&Image> {
        self.images.iter().find(|image| image.name == name)
    }

    /// Where external data begins: the tree's size, rounded up to four bytes.
    pub fn external_base(&self) -> u64 {
        (u64::from(self.total_size) + 3) & !3
    }
}

/// Read the image list of the FIT at the start of `bytes`.
///
/// It returns `None` for anything that is not a FIT. That is a blob with no
/// devicetree magic, or a header that points outside `bytes`. It is also a tree
/// with no `/images` node, which is a plain devicetree.
pub fn read(bytes: &[u8]) -> Option<Fit> {
    if bytes.get(..4)? != MAGIC {
        return None;
    }
    let total_size = be32(bytes, 4)?;
    let structure = be32(bytes, 8)? as usize;
    let strings = be32(bytes, 12)? as usize;
    let end = (total_size as usize).min(bytes.len());
    if structure >= end {
        return None;
    }

    let mut images: Vec<Image> = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut saw_images = false;
    let mut complete = false;
    let mut at = structure;
    // Whether the image node being read was listed, or fell past the cap.
    let mut kept = false;

    while let Some(token) = (at + 4 <= end).then(|| be32(bytes, at)).flatten() {
        at += 4;
        match token {
            BEGIN_NODE => {
                let Some(name) = c_string(&bytes[..end], at) else {
                    break;
                };
                at = align4(at + name.len() + 1);
                path.push(name);
                let under_images = path.get(1).is_some_and(|node| node == "images");
                if path.len() == 2 && under_images {
                    saw_images = true;
                }
                if path.len() == 3 && under_images {
                    // An image past the cap is not listed, and its properties
                    // must not land on the last image that was.
                    kept = images.len() < IMAGES_MAX;
                    if kept {
                        images.push(Image {
                            name: clean(&path[2]),
                            data: None,
                        });
                    }
                }
            }
            END_NODE => {
                if path.pop().is_none() {
                    break;
                }
            }
            PROP => {
                let (Some(length), Some(name_at)) = (be32(bytes, at), be32(bytes, at + 4)) else {
                    break;
                };
                at += 8;
                let value = at;
                let Some(value_end) = value.checked_add(length as usize).filter(|&e| e <= end)
                else {
                    break;
                };
                at = align4(value_end);
                let in_image = path.len() == 3 && path[1] == "images";
                let Some(image) = images.last_mut().filter(|_| in_image && kept) else {
                    continue;
                };
                let Some(property) = strings
                    .checked_add(name_at as usize)
                    .and_then(|from| c_string(bytes, from))
                else {
                    continue;
                };
                let unplaced = Extent {
                    offset: 0,
                    size: None,
                };
                match (property.as_str(), length) {
                    ("data-offset", 4) => {
                        // Placed once the header's size is known, below.
                        image.data.get_or_insert(unplaced).offset =
                            u64::from(be32(bytes, value)?) | EXTERNAL;
                    }
                    ("data-size", 4) => {
                        image.data.get_or_insert(unplaced).size =
                            Some(u64::from(be32(bytes, value)?));
                    }
                    ("data", _) => {
                        image.data = Some(Extent {
                            offset: value as u64,
                            size: Some(u64::from(length)),
                        });
                    }
                    _ => {}
                }
            }
            NOP => {}
            END => {
                complete = true;
                break;
            }
            _ => break,
        }
    }

    if !saw_images {
        return None;
    }
    let mut fit = Fit {
        total_size,
        images,
        complete,
    };
    let base = fit.external_base();
    for image in &mut fit.images {
        image.data = match image.data {
            Some(extent) if extent.offset & EXTERNAL != 0 => Some(Extent {
                offset: base + (extent.offset & !EXTERNAL),
                size: extent.size,
            }),
            // A size with no offset says nothing about where the bytes are.
            Some(extent) if extent.offset == 0 => None,
            other => other,
        };
    }
    Some(fit)
}

/// Marks an offset still relative to the end of the tree, until the walk ends.
/// `data-offset` is a `u32`, so the bit is free.
const EXTERNAL: u64 = 1 << 63;

/// The big-endian `u32` at `at`, if `bytes` holds it.
fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// The NUL-terminated string at `at`, if it ends inside `bytes`.
fn c_string(bytes: &[u8], at: usize) -> Option<String> {
    let rest = bytes.get(at..)?;
    let length = rest.iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(&rest[..length]).into_owned())
}

/// `name`, cut to [`NAME_MAX`] characters, with each control character replaced by
/// `U+FFFD` so it is safe to print.
fn clean(name: &str) -> String {
    super::printable(&name.chars().take(NAME_MAX).collect::<String>())
}

/// `at`, rounded up to four bytes.
fn align4(at: usize) -> usize {
    (at + 3) & !3
}

/// A FIT built by hand, for tests here and in the write plan.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    /// An image for [`fit`]: its name, and its external data's offset and size.
    pub struct External<'a> {
        /// The image node's name.
        pub name: &'a str,
        /// `data-offset`, from the end of the tree.
        pub offset: u32,
        /// `data-size`.
        pub size: u32,
    }

    /// A FIT whose `/images` node holds `images`, each with external data.
    pub fn fit(images: &[External<'_>]) -> Vec<u8> {
        let mut strings = Vec::new();
        let data_offset = strings.len() as u32;
        strings.extend_from_slice(b"data-offset\0");
        let data_size = strings.len() as u32;
        strings.extend_from_slice(b"data-size\0");
        let description = strings.len() as u32;
        strings.extend_from_slice(b"description\0");

        let mut structure = Vec::new();
        let node = |structure: &mut Vec<u8>, name: &str| {
            structure.extend_from_slice(&super::BEGIN_NODE.to_be_bytes());
            structure.extend_from_slice(name.as_bytes());
            structure.push(0);
            while !structure.len().is_multiple_of(4) {
                structure.push(0);
            }
        };
        let prop = |structure: &mut Vec<u8>, name: u32, value: &[u8]| {
            structure.extend_from_slice(&super::PROP.to_be_bytes());
            structure.extend_from_slice(&(value.len() as u32).to_be_bytes());
            structure.extend_from_slice(&name.to_be_bytes());
            structure.extend_from_slice(value);
            while !structure.len().is_multiple_of(4) {
                structure.push(0);
            }
        };
        node(&mut structure, "");
        prop(&mut structure, description, b"a test FIT\0");
        node(&mut structure, "images");
        for image in images {
            node(&mut structure, image.name);
            prop(&mut structure, data_size, &image.size.to_be_bytes());
            prop(&mut structure, data_offset, &image.offset.to_be_bytes());
            structure.extend_from_slice(&super::END_NODE.to_be_bytes());
        }
        structure.extend_from_slice(&super::END_NODE.to_be_bytes());
        node(&mut structure, "configurations");
        structure.extend_from_slice(&super::END_NODE.to_be_bytes());
        structure.extend_from_slice(&super::END_NODE.to_be_bytes());
        structure.extend_from_slice(&super::END.to_be_bytes());

        let header = 40usize;
        let reserve = header;
        let structure_at = reserve + 16;
        let strings_at = structure_at + structure.len();
        let total = strings_at + strings.len();
        let mut blob = vec![0u8; total];
        blob[..4].copy_from_slice(&super::MAGIC);
        blob[4..8].copy_from_slice(&(total as u32).to_be_bytes());
        blob[8..12].copy_from_slice(&(structure_at as u32).to_be_bytes());
        blob[12..16].copy_from_slice(&(strings_at as u32).to_be_bytes());
        blob[16..20].copy_from_slice(&(reserve as u32).to_be_bytes());
        blob[20..24].copy_from_slice(&17u32.to_be_bytes());
        blob[24..28].copy_from_slice(&16u32.to_be_bytes());
        blob[32..36].copy_from_slice(&(strings.len() as u32).to_be_bytes());
        blob[36..40].copy_from_slice(&(structure.len() as u32).to_be_bytes());
        blob[structure_at..strings_at].copy_from_slice(&structure);
        blob[strings_at..].copy_from_slice(&strings);
        blob
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{External, fit};
    use super::*;

    /// The layout edk2-rk3576 builds: U-Boot's stages, then the 192 KiB `nvdata`
    /// image last.
    fn edk2_like() -> Vec<u8> {
        fit(&[
            External {
                name: "uboot",
                offset: 0,
                size: 0x1000,
            },
            External {
                name: "atf-1",
                offset: 0x1000,
                size: 0x800,
            },
            External {
                name: NVDATA,
                offset: 0x1800,
                size: 192 * 1024,
            },
        ])
    }

    #[test]
    fn a_fits_images_are_listed_with_where_their_data_lies() {
        let bytes = edk2_like();
        let fit = read(&bytes).expect("a FIT");
        assert!(fit.complete);
        let names: Vec<&str> = fit.images.iter().map(|image| image.name.as_str()).collect();
        assert_eq!(names, ["uboot", "atf-1", "nvdata"]);

        let base = (bytes.len() as u64 + 3) & !3;
        assert_eq!(fit.external_base(), base);
        assert_eq!(
            fit.image(NVDATA).and_then(|image| image.data),
            Some(Extent {
                offset: base + 0x1800,
                size: Some(192 * 1024),
            })
        );
    }

    /// A devicetree with no `/images` node is a plain devicetree, not a FIT.
    #[test]
    fn a_tree_without_images_is_not_a_fit() {
        let mut bytes = fit(&[]);
        // Rename `images` to `imagex`: the same tree, with no image list.
        let at = bytes
            .windows(6)
            .position(|window| window == b"images")
            .expect("the node name is in the blob");
        bytes[at + 5] = b'x';
        assert_eq!(read(&bytes), None);
        assert_eq!(read(b"not a tree"), None);
        assert_eq!(read(&MAGIC), None, "a header that ends at the magic");
    }

    /// A tree that runs past the bytes read yields what came before, marked
    /// incomplete, and never reads past the end.
    #[test]
    fn a_tree_cut_short_lists_what_it_read() {
        let bytes = edk2_like();
        let cut = bytes
            .windows(6)
            .position(|window| window == b"nvdata")
            .expect("the last image's name");
        let fit = read(&bytes[..cut]).expect("still a FIT");
        assert!(!fit.complete);
        let names: Vec<&str> = fit.images.iter().map(|image| image.name.as_str()).collect();
        assert_eq!(names, ["uboot", "atf-1"]);
        for len in 0..bytes.len() {
            let _ = read(&bytes[..len]);
        }
    }

    /// A name carrying a control character is printed with a replacement character.
    #[test]
    fn an_image_name_is_safe_to_print() {
        let bytes = fit(&[External {
            name: "a\x1bb",
            offset: 0,
            size: 1,
        }]);
        let fit = read(&bytes).expect("a FIT");
        assert_eq!(fit.images[0].name, "a\u{fffd}b");
    }
}
