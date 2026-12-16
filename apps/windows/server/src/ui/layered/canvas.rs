//! 合成用的位图：一张 top-down 32bpp DIB 与内存 DC。

use std::cell::{RefCell, RefMut};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::core::{Error, Result};

/// 一张 top-down 32bpp DIB 与选进了它的内存 DC。像素只能经 [`Self::pixels`]（`&mut self`）访问，
/// 保证 GDI 在画的时候没有 Rust 侧切片指着同一块内存。
pub(super) struct Canvas {
    dib: HBITMAP,
    memdc: HDC,
    previous: HGDIOBJ,
    bits: *mut u8,
    len: usize,
    pub(super) size: (i32, i32),
}

impl Canvas {
    pub(super) fn new(w: i32, h: i32) -> Result<Self> {
        let len = usize::try_from(w)
            .ok()
            .zip(usize::try_from(h).ok())
            .and_then(|(w, h)| w.checked_mul(h))
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|&bytes| bytes > 0 && bytes <= isize::MAX as usize)
            .ok_or(Error::from(E_FAIL))?;
        let header = BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // 负高 = top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let bmi = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        let mut bits = core::ptr::null_mut();
        let dib = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)? };
        let (memdc, previous) = unsafe {
            let memdc = CreateCompatibleDC(None);
            (memdc, SelectObject(memdc, dib.into()))
        };
        if bits.is_null() || dib.is_invalid() || memdc.is_invalid() || previous.is_invalid() {
            unsafe {
                let _ = DeleteDC(memdc);
                let _ = DeleteObject(dib.into());
            }
            return Err(Error::from(E_FAIL));
        }
        Ok(Self {
            dib,
            memdc,
            previous,
            bits: bits.cast(),
            len,
            size: (w, h),
        })
    }

    pub(super) fn dc(&self) -> HDC {
        self.memdc
    }

    /// 像素（BGRA，top-down）。先 `GdiFlush` 把批量的 GDI 调用落到位图上。
    pub(super) fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: 缓冲由 CreateDIBSection 分配、w*h*4 字节连续、随 dib 存活；`&mut self` 保证独占。
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, self.len)
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.memdc, self.previous);
            let _ = DeleteDC(self.memdc);
            let _ = DeleteObject(self.dib.into());
        }
    }
}

/// 各窗口保留自己的 DC。同步消息重入时拒绝第二次借出画布。
#[derive(Default)]
pub(in crate::ui) struct Surface(RefCell<Option<Canvas>>);

impl Surface {
    pub(super) fn canvas(&self, width: i32, height: i32) -> Result<RefMut<'_, Canvas>> {
        let mut slot = self.0.try_borrow_mut().map_err(|_| Error::from(E_FAIL))?;
        let resize = |capacity: i32, requested: i32, unit: i32| {
            requested > capacity || (capacity > unit && requested.saturating_mul(4) < capacity)
        };
        if slot.as_ref().is_none_or(|canvas| {
            resize(canvas.size.0, width, 64) || resize(canvas.size.1, height, 32)
        }) {
            let rounded = |value: i32, unit: i32| {
                value
                    .checked_add(unit - 1)
                    .map_or(value, |padded| padded / unit * unit)
            };
            *slot = Some(Canvas::new(rounded(width, 64), rounded(height, 32))?);
        }
        RefMut::filter_map(slot, Option::as_mut).map_err(|_| Error::from(E_FAIL))
    }
}

#[cfg(test)]
mod tests {
    use super::Surface;

    #[test]
    fn stable_frames_reuse_the_dib_and_dc() {
        let owner = Surface::default();
        let dc = owner.canvas(160, 70).unwrap().dc();
        let mut creates = 1;
        for frame in 1..120 {
            let canvas = owner.canvas(160 + frame % 16, 70).unwrap();
            creates += i32::from(canvas.dc() != dc);
        }
        assert_eq!(creates, 1);
        let canvas = owner.canvas(640, 70).unwrap();
        assert!(canvas.size.0 >= 640);
        assert_ne!(canvas.dc(), dc);
        eprintln!("DIBs across 120 simulated candidate frames: 120 -> {creates}");
    }
}
