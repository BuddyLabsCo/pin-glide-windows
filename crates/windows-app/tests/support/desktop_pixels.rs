use std::{fs, io::Write, path::Path, ptr};

use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
    },
};

pub(crate) fn capture_rgb(window: HWND, origin: (i32, i32), size: (i32, i32)) -> Vec<u8> {
    rgb(&capture_bgra(window, origin, size))
}

pub(crate) fn rgb(pixels: &[[u8; 4]]) -> Vec<u8> {
    pixels
        .iter()
        .flat_map(|[blue, green, red, _]| [*red, *green, *blue])
        .collect()
}

pub(crate) fn capture_bgra(
    window: HWND,
    (left, top): (i32, i32),
    (width, height): (i32, i32),
) -> Vec<[u8; 4]> {
    // SAFETY: the window is live and the DIB buffer stays allocated until its pixels are copied.
    unsafe {
        let client = GetDC(window);
        assert!(!client.is_null());
        let target = CreateCompatibleDC(client);
        assert!(!target.is_null());
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut pixels = ptr::null_mut();
        let image = CreateDIBSection(
            client,
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut pixels,
            ptr::null_mut(),
            0,
        );
        assert!(!image.is_null() && !pixels.is_null());
        let previous = SelectObject(target, image);
        let copied = BitBlt(
            target,
            0,
            0,
            width,
            height,
            client,
            left,
            top,
            SRCCOPY | CAPTUREBLT,
        );
        let frame = std::slice::from_raw_parts(pixels.cast::<[u8; 4]>(), (width * height) as usize)
            .to_vec();
        SelectObject(target, previous);
        DeleteObject(image);
        DeleteDC(target);
        ReleaseDC(window, client);
        assert_ne!(copied, 0);
        frame
    }
}

pub(crate) fn write_ppm(path: &Path, (width, height): (i32, i32), rgb: &[u8]) {
    let mut file = fs::File::create(path).unwrap();
    write!(file, "P6\n{width} {height}\n255\n").unwrap();
    file.write_all(rgb).unwrap();
}
