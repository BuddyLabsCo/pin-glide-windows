use std::result::Result::Ok;
use std::{io, ptr};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, SIZE},
    Graphics::{
        Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP,
            HDC, SelectObject,
        },
        GdiPlus::*,
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SW_SHOWNOACTIVATE, ShowWindow, ULW_ALPHA,
        UpdateLayeredWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    },
};

use super::Display;
use crate::platform::{wide, win32_result};

pub(crate) struct DisplayNumber(HWND);

impl Drop for DisplayNumber {
    fn drop(&mut self) {
        // SAFETY: this owner drops the window on the same UI thread that created it.
        unsafe { DestroyWindow(self.0) };
    }
}

impl DisplayNumber {
    pub(crate) fn show(display: Display, number: usize) -> io::Result<Self> {
        let artwork = Numeral::draw(number, display.scale)?;
        let [left, _, _, bottom] = display.work;
        let inset = (48.0 * display.scale).round() as i32;
        let position = POINT {
            x: left + inset - artwork.outline_left,
            y: bottom - inset - artwork.outline_bottom,
        };
        #[cfg(test)]
        if let Some(directory) =
            std::env::var_os("PINGLIDE_DISPLAY_EVIDENCE").map(std::path::PathBuf::from)
        {
            // SAFETY: the owned, top-down DIB keeps all of these pixels live.
            let pixels = unsafe {
                std::slice::from_raw_parts(
                    artwork.pixels,
                    (artwork.size.cx * artwork.size.cy * 4) as usize,
                )
            };
            std::fs::write(directory.join(format!("number-{number}.bgra")), pixels)?;
            std::fs::write(
                directory.join(format!("number-{number}.position")),
                format!(
                    "{} {} {} {}",
                    position.x, position.y, artwork.size.cx, artwork.size.cy
                ),
            )?;
        }
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        // SAFETY: STATIC is a system class. UpdateLayeredWindow copies the live DIB, and the
        // tool window is shown without activation or mouse input.
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_TRANSPARENT,
                wide("STATIC").as_ptr(),
                ptr::null(),
                WS_POPUP,
                position.x,
                position.y,
                artwork.size.cx,
                artwork.size.cy,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error());
            }
            let window = Self(hwnd);
            win32_result(UpdateLayeredWindow(
                hwnd,
                ptr::null_mut(),
                &position,
                &artwork.size,
                artwork.surface.dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            ))?;
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Ok(window)
        }
    }
}

struct GdiPlus(usize);

impl Drop for GdiPlus {
    fn drop(&mut self) {
        // SAFETY: the token was initialized and all GDI+ objects have been dropped.
        unsafe { GdiplusShutdown(self.0) };
    }
}

struct Resource<T>(*mut T, unsafe extern "system" fn(*mut T) -> Status);

impl<T> Resource<T> {
    fn new(
        create: impl FnOnce(*mut *mut T) -> Status,
        delete: unsafe extern "system" fn(*mut T) -> Status,
    ) -> io::Result<Self> {
        let mut raw = ptr::null_mut();
        check(create(&raw mut raw))?;
        Ok(Self(raw, delete))
    }
}

impl<T> Drop for Resource<T> {
    fn drop(&mut self) {
        // SAFETY: this is the matching destructor for the owned object.
        unsafe { (self.1)(self.0) };
    }
}

fn check(status: Status) -> io::Result<()> {
    if status == windows_sys::Win32::Graphics::GdiPlus::Ok {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "Could not draw the display number (GDI+ {status})"
    )))
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: delete the private DC before deleting the bitmap selected into it.
        unsafe {
            DeleteDC(self.dc);
            DeleteObject(self.bitmap);
        }
    }
}

impl Surface {
    fn new(size: SIZE) -> io::Result<(Self, *const u8)> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the writable pointer receives the DIB's pixel storage. Surface owns both handles.
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            if dc.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut surface = Self {
                dc,
                bitmap: ptr::null_mut(),
            };
            let mut bits = ptr::null_mut();
            surface.bitmap =
                CreateDIBSection(dc, &info, DIB_RGB_COLORS, &raw mut bits, ptr::null_mut(), 0);
            if surface.bitmap.is_null() || SelectObject(dc, surface.bitmap).is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok((surface, bits.cast()))
        }
    }
}

struct Numeral {
    surface: Surface,
    size: SIZE,
    outline_left: i32,
    outline_bottom: i32,
    #[cfg(test)]
    pixels: *const u8,
}

impl Numeral {
    fn draw(number: usize, scale: f32) -> io::Result<Self> {
        let mut token = 0;
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..Default::default()
        };
        let text = wide(&number.to_string());
        // SAFETY: each call uses live owned GDI+ objects. The borrowed DIB outlives the GDI+ image.
        unsafe {
            check(GdiplusStartup(&raw mut token, &input, ptr::null_mut()))?;
            let _session = GdiPlus(token);
            let family = Resource::new(
                |out| GdipCreateFontFamilyFromName(wide("Segoe UI").as_ptr(), ptr::null_mut(), out),
                GdipDeleteFontFamily,
            )?;
            let path = Resource::new(|out| GdipCreatePath(FillModeWinding, out), GdipDeletePath)?;
            check(GdipAddPathString(
                path.0,
                text.as_ptr(),
                -1,
                family.0,
                FontStyleBold,
                120.0 * scale,
                &RectF::default(),
                ptr::null(),
            ))?;
            let mut bounds = RectF::default();
            check(GdipGetPathWorldBounds(
                path.0,
                &raw mut bounds,
                ptr::null(),
                ptr::null(),
            ))?;
            let padding = (12.0 * scale).ceil() as i32;
            let stroke = (4.0 * scale).round() as i32;
            let height = bounds.Height.ceil() as i32;
            let size = SIZE {
                cx: bounds.Width.ceil() as i32 + padding * 2,
                cy: height + padding * 2,
            };
            let (surface, pixels) = Surface::new(size)?;
            // PixelFormat32bppPARGB stores the premultiplied BGRA expected by UpdateLayeredWindow.
            const PREMULTIPLIED_ARGB: i32 = 0x000e_200b;
            let bitmap = Resource::new(
                |out: *mut *mut GpImage| {
                    GdipCreateBitmapFromScan0(
                        size.cx,
                        size.cy,
                        size.cx * 4,
                        PREMULTIPLIED_ARGB,
                        pixels,
                        out.cast(),
                    )
                },
                GdipDisposeImage,
            )?;
            let graphics = Resource::new(
                |out| GdipGetImageGraphicsContext(bitmap.0, out),
                GdipDeleteGraphics,
            )?;
            check(GdipGraphicsClear(graphics.0, 0))?;
            paint(graphics.0, path.0, bounds, padding as f32, scale)?;
            drop(graphics);
            drop(bitmap);
            Ok(Self {
                surface,
                size,
                outline_left: padding - stroke,
                outline_bottom: padding + height + stroke,
                #[cfg(test)]
                pixels,
            })
        }
    }
}

unsafe fn paint(
    graphics: *mut GpGraphics,
    path: *mut GpPath,
    bounds: RectF,
    padding: f32,
    scale: f32,
) -> io::Result<()> {
    // SAFETY: the caller owns the two objects for these synchronous drawing operations.
    unsafe {
        check(GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias8x8))?;
        let pen = |color, width| {
            let pen = Resource::new(
                |out| GdipCreatePen1(color, width * scale, UnitPixel, out),
                GdipDeletePen,
            )?;
            check(GdipSetPenLineJoin(pen.0, LineJoinRound))?;
            Ok::<_, io::Error>(pen)
        };
        check(GdipTranslateWorldTransform(
            graphics,
            padding - bounds.X,
            padding - bounds.Y + 2.0 * scale,
            MatrixOrderPrepend,
        ))?;
        for (color, width) in [
            (0x1800_0000, 15.0),
            (0x2800_0000, 12.0),
            (0x4000_0000, 10.0),
        ] {
            check(GdipDrawPath(graphics, pen(color, width)?.0, path))?;
        }
        check(GdipTranslateWorldTransform(
            graphics,
            0.0,
            -2.0 * scale,
            MatrixOrderPrepend,
        ))?;
        check(GdipDrawPath(graphics, pen(0xffff_ffff, 8.0)?.0, path))?;
        let green = Resource::new(
            |out: *mut *mut GpBrush| GdipCreateSolidFill(0xff00_6b60, out.cast()),
            GdipDeleteBrush,
        )?;
        check(GdipFillPath(graphics, green.0, path))
    }
}
