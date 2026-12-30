/// Project the center of a physical pixel, including points past either edge.
pub fn image_offset(pixel: i64, client: u32, image: u32) -> Option<i64> {
    if client == 0 || image == 0 {
        return None;
    }
    let center = 2 * i128::from(pixel) + 1;
    i64::try_from((center * i128::from(image)).div_euclid(2 * i128::from(client))).ok()
}

/// Map a viewer client pixel to the source image using pixel centers.
/// The whole swapchain is stretched to the client; no implicit DPI conversion.
pub fn image_point(point: [i32; 2], client: [u32; 2], image: [u32; 2]) -> Option<[i32; 2]> {
    if client.contains(&0) || image.contains(&0) || image.iter().any(|n| *n > i32::MAX as u32) {
        return None;
    }
    let mut result = [0; 2];
    for axis in 0..2 {
        if point[axis] < 0 || point[axis] as u32 >= client[axis] {
            return None;
        }
        result[axis] = image_offset(i64::from(point[axis]), client[axis], image[axis])? as i32;
    }
    Some(result)
}
