use baad_shared::{BundleFile, BundlePatchPack, BundlePatchPackInfo};
use memorypack::{MemoryPackDeserialize, MemoryPackError, MemoryPackReader};

/// A complete JP BundlePackingInfo file. The MemoryPack derive for a regular
/// object ignores its member count, so it cannot distinguish the r96 and r98
/// layouts.
pub(super) struct PackingCatalog(pub(super) BundlePatchPackInfo);

impl MemoryPackDeserialize for PackingCatalog {
    fn deserialize(reader: &mut MemoryPackReader) -> Result<Self, MemoryPackError> {
        expect_fields(reader, "BundlePatchPackInfo", 4)?;
        let mut pack_fields = None;
        let mut pack = |reader: &mut MemoryPackReader| read_pack(reader, &mut pack_fields);
        let catalog = BundlePatchPackInfo {
            milestone: reader.read_string()?,
            patch_version: reader.read_i32()?,
            full_patch_packs: collection(reader, &mut pack)?,
            update_packs: collection(reader, pack)?
        };
        if reader.read_bytes(1).is_ok() {
            return Err(MemoryPackError::DeserializationError(
                "Trailing bytes in BundlePatchPackInfo".into()
            ));
        }
        Ok(Self(catalog))
    }
}

fn expect_fields(
    reader: &mut MemoryPackReader,
    name: &str,
    expected: u8
) -> Result<(), MemoryPackError> {
    let count = reader.read_u8()?;
    if count != expected {
        return Err(MemoryPackError::DeserializationError(format!(
            "Unexpected {name} member count {count}, expected {expected}"
        )));
    }
    Ok(())
}

fn length(reader: &mut MemoryPackReader) -> Result<usize, MemoryPackError> {
    match reader.read_i32()? {
        -1 => Ok(0), // MemoryPack null collection
        n => usize::try_from(n).map_err(|_| MemoryPackError::InvalidLength(n))
    }
}

fn collection<T>(
    reader: &mut MemoryPackReader,
    mut item: impl FnMut(&mut MemoryPackReader) -> Result<T, MemoryPackError>
) -> Result<Vec<T>, MemoryPackError> {
    // Only allocate for items successfully read from the source.
    let count = length(reader)?;
    let mut values = Vec::new();
    for _ in 0..count {
        values.push(item(reader)?);
    }
    Ok(values)
}

fn read_pack(
    reader: &mut MemoryPackReader,
    pack_fields: &mut Option<u8>
) -> Result<BundlePatchPack, MemoryPackError> {
    let fields = reader.read_u8()?;
    if *pack_fields.get_or_insert(fields) != fields {
        return Err(MemoryPackError::DeserializationError("Mixed BundlePatchPack layouts".into()));
    }
    let current = match fields {
        6 => false,
        8 => true,
        count => {
            return Err(MemoryPackError::DeserializationError(format!(
                "Unexpected BundlePatchPack member count {count}, expected 6 or 8"
            )));
        }
    };
    let pack = BundlePatchPack {
        pack_name: reader.read_string()?,
        pack_size: reader.read_i64()?,
        crc: reader.read_i64()?,
        is_prologue: reader.read_bool()?,
        is_split_download: reader.read_bool()?,
        bundle_files: collection(reader, |reader| read_file(reader, current))?
    };
    if current {
        // EntryOffsets and EntryCompressedSizes are ZIP access metadata. The
        // download path reads the ZIP and checks extracted members by size/CRC.
        for _ in 0..2 {
            let count = length(reader)?;
            for _ in 0..count {
                reader.read_i64()?;
            }
        }
    }
    Ok(pack)
}

fn read_file(reader: &mut MemoryPackReader, current: bool) -> Result<BundleFile, MemoryPackError> {
    expect_fields(reader, "BundleFile", if current { 8 } else { 7 })?;
    let name = reader.read_string()?;
    let size = reader.read_i64()?;
    let is_prologue = reader.read_bool()?;
    let crc = reader.read_i64()?;
    let is_split_download = reader.read_bool()?;
    if current {
        // The r98 Hash is the bundle name's hash, not a content MD5.
        reader.read_string()?;
    }
    Ok(BundleFile {
        name,
        size,
        is_prologue,
        crc,
        is_split_download,
        file_hash: reader.read_u64()?,
        signature: reader.read_string()?
    })
}

#[cfg(test)]
mod tests {
    use memorypack::{MemoryPackSerialize, MemoryPackSerializer, MemoryPackWriter};

    use super::*;

    fn fixture(header: u8, pack_fields: u8, file_fields: u8) -> Result<Vec<u8>, MemoryPackError> {
        let mut writer = MemoryPackWriter::new();
        // One full pack with one split member, followed by an empty update
        // list.
        (header, "revision", 10_i32, 1_i32).serialize(&mut writer)?;
        (pack_fields, "pack.zip", 200_i64, 12_i64, false, false, 1_i32).serialize(&mut writer)?;
        (file_fields, "a.bundle", 100_i64, true, 13_i64, true).serialize(&mut writer)?;
        if file_fields == 8 {
            writer.write_string("bundle-name-hash")?;
        }
        (64_u64, "signature").serialize(&mut writer)?;
        if pack_fields == 8 {
            (vec![4_i64], vec![20_i64]).serialize(&mut writer)?;
        }
        writer.write_i32(0)?;
        Ok(writer.buffer)
    }

    #[test]
    fn reads_both_layouts_without_changing_member_verification() -> Result<(), MemoryPackError> {
        for (pack_fields, file_fields) in [(6, 7), (8, 8)] {
            let bytes = fixture(4, pack_fields, file_fields)?;
            let catalog = MemoryPackSerializer::deserialize::<PackingCatalog>(&bytes)?.0;
            assert_eq!(catalog.milestone, "revision");
            assert_eq!(catalog.patch_version, 10);
            assert!(catalog.update_packs.is_empty());
            let [pack] = catalog.full_patch_packs.as_slice() else { panic!("expected one pack") };
            assert_eq!((&*pack.pack_name, pack.pack_size, pack.crc), ("pack.zip", 200, 12));
            let [file] = pack.bundle_files.as_slice() else { panic!("expected one file") };
            assert_eq!((&*file.name, file.size, file.crc), ("a.bundle", 100, 13));
            assert!(file.is_prologue && file.is_split_download);
            assert_eq!((file.file_hash, &*file.signature), (64, "signature"));
        }
        Ok(())
    }

    #[test]
    fn rejects_unknown_and_mismatched_member_counts() -> Result<(), MemoryPackError> {
        for (root, pack, file) in [(5, 6, 7), (4, 7, 7), (4, 6, 8), (4, 8, 7), (4, 8, 9)] {
            let bytes = fixture(root, pack, file)?;
            assert!(MemoryPackSerializer::deserialize::<PackingCatalog>(&bytes).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_a_different_layout_in_the_update_list() -> Result<(), MemoryPackError> {
        let mut bytes = fixture(4, 6, 7)?;
        bytes.truncate(bytes.len() - 4);
        let current = fixture(4, 8, 8)?;
        let mut reader = MemoryPackReader::new(&current);
        expect_fields(&mut reader, "BundlePatchPackInfo", 4)?;
        reader.read_string()?;
        reader.read_i32()?;
        // Use the full pack list from the current fixture as the update pack
        // list.
        bytes.extend_from_slice(&current[reader.position() as usize..current.len() - 4]);
        assert!(matches!(
            MemoryPackSerializer::deserialize::<PackingCatalog>(&bytes),
            Err(MemoryPackError::DeserializationError(message)) if message == "Mixed BundlePatchPack layouts"
        ));
        Ok(())
    }

    #[test]
    fn requires_the_complete_catalog() -> Result<(), MemoryPackError> {
        for (pack_fields, file_fields) in [(6, 7), (8, 8)] {
            let mut bytes = fixture(4, pack_fields, file_fields)?;
            for end in 0..bytes.len() {
                assert!(
                    MemoryPackSerializer::deserialize::<PackingCatalog>(&bytes[..end]).is_err()
                );
            }
            bytes.push(0);
            assert!(MemoryPackSerializer::deserialize::<PackingCatalog>(&bytes).is_err());
        }
        Ok(())
    }
}
