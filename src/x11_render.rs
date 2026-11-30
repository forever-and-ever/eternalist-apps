use x11rb::protocol::render::{PictType, Pictformat, Pictforminfo};

pub(crate) fn argb32_format(formats: &[Pictforminfo]) -> Option<Pictformat> {
    formats
        .iter()
        .find(|format| {
            format.type_ == PictType::DIRECT
                && format.depth == 32
                && format.direct.red_shift == 16
                && format.direct.red_mask == 0xff
                && format.direct.green_shift == 8
                && format.direct.green_mask == 0xff
                && format.direct.blue_shift == 0
                && format.direct.blue_mask == 0xff
                && format.direct.alpha_shift == 24
                && format.direct.alpha_mask == 0xff
        })
        .map(|format| format.id)
}

pub(crate) fn argb_bytes(rgba: &[u8], little_endian: bool) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| {
            let argb = u32::from(pixel[3]) << 24
                | u32::from(pixel[0]) << 16
                | u32::from(pixel[1]) << 8
                | u32::from(pixel[2]);
            if little_endian {
                argb.to_le_bytes()
            } else {
                argb.to_be_bytes()
            }
        })
        .collect()
}
