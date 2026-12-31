//! Reading, writing and shrinking pictures (screenshots and thumbnails).
use crate::common::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::*;
use windows::core::*;

fn factory() -> Result<IWICImagingFactory> { unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) } }
fn variant(vt: VARENUM, v: VARIANT_0_0_0) -> VARIANT { VARIANT { Anonymous: VARIANT_0 { Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 { vt, Anonymous: v, ..Default::default() }) } } }
/// A number in the wrapping COM settings want.
pub fn variant_u32(v: u32) -> VARIANT { variant(VT_UI4, VARIANT_0_0_0 { ulVal: v }) }

pub fn write_image(path: &str, img: &Image, jpg: bool, quality: i32) -> Result<()> { unsafe {
    let f = factory()?;
    let (s, e) = (f.CreateStream()?, f.CreateEncoder(if jpg { &GUID_ContainerFormatJpeg } else { &GUID_ContainerFormatPng }, std::ptr::null())?);
    s.InitializeFromFilename(&w(path), GENERIC_WRITE.0)?;
    e.Initialize(&s, WICBitmapEncoderNoCache)?;
    let (mut fr, mut bag) = (None, None);
    e.CreateNewFrame(&mut fr, &mut bag)?;
    let fr = fr.ok_or(E_POINTER)?;
    if jpg && let Some(b) = &bag { // full colour detail keeps red HUD text sharp
        let name = |s: PCWSTR| PROPBAG2 { pstrName: PWSTR(s.0 as _), ..Default::default() };
        let sub = if quality >= 90 { WICJpegYCrCbSubsampling444 } else { WICJpegYCrCbSubsampling420 };
        b.Write(2, [name(w!("ImageQuality")), name(w!("JpegYCrCbSubsampling"))].as_ptr(), [variant(VT_R4, VARIANT_0_0_0 { fltVal: quality as f32 / 100. }), variant(VT_UI1, VARIANT_0_0_0 { bVal: sub.0 as u8 })].as_ptr())?;
    }
    let mut pf = GUID_WICPixelFormat24bppBGR;
    fr.Initialize(bag.as_ref())?;
    fr.SetSize(img.w as u32, img.h as u32)?;
    fr.SetPixelFormat(&mut pf)?;
    let (b, cv) = (f.CreateBitmapFromMemory(img.w as u32, img.h as u32, &GUID_WICPixelFormat32bppBGR, img.w as u32 * 4, &img.px)?, f.CreateFormatConverter()?);
    cv.Initialize(&b, &pf, WICBitmapDitherTypeNone, None, 0., WICBitmapPaletteTypeCustom)?;
    fr.WriteSource(&cv, std::ptr::null())?;
    fr.Commit()?;
    e.Commit()
} }

fn open(path: &str) -> Result<(IWICImagingFactory, IWICBitmapFrameDecode, u32, u32)> { unsafe {
    let f = factory()?;
    let fr = f.CreateDecoderFromFilename(&w(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?.GetFrame(0)?;
    let (mut x, mut y) = (0, 0);
    fr.GetSize(&mut x, &mut y)?;
    if x == 0 || y == 0 { return Err(E_FAIL.into()) }
    Ok((f, fr, x, y))
} }
pub fn image_size(path: &str) -> Option<(i32, i32)> { open(path).ok().map(|i| (i.2 as i32, i.3 as i32)) }
/// Scaled down to fit.
pub fn read_image(path: &str, max_w: i32, max_h: i32) -> Option<Image> {
    let read = || -> Result<Image> { unsafe {
        let (f, fr, x, y) = open(path)?;
        let k = (max_w as f64 / x as f64).min(max_h as f64 / y as f64).min(1.);
        let (w, h) = (((x as f64 * k).round() as i32).max(1), ((y as f64 * k).round() as i32).max(1));
        let (cv, sc) = (f.CreateFormatConverter()?, f.CreateBitmapScaler()?);
        cv.Initialize(&fr, &GUID_WICPixelFormat32bppBGR, WICBitmapDitherTypeNone, None, 0., WICBitmapPaletteTypeCustom)?;
        sc.Initialize(&cv, w as u32, h as u32, WICBitmapInterpolationModeFant)?;
        let mut px = vec![0; (w * h * 4) as usize];
        sc.CopyPixels(std::ptr::null(), w as u32 * 4, &mut px)?;
        Ok(Image { w, h, px })
    } };
    read().ok()
}

/// Every pixel becomes the average of the ones it covers.
pub fn shrink(t: &Image, w: i32) -> Image {
    if t.w == 0 || t.h == 0 { return Image::default() }
    let rw = w.min(t.w);
    let rh = (t.h * rw / t.w).max(1);
    let mut r = Image { w: rw, h: rh, px: vec![0; (rw * rh * 4) as usize] };
    let span = |i: i32, from: i32, to: i32| { let a = i * from / to; a..((i + 1) * from / to).max(a + 1) };
    for y in 0..rh { for x in 0..rw {
        let (mut c, mut n) = ([0u32; 3], 0);
        for j in span(y, t.h, rh) { for i in span(x, t.w, rw) {
            let p = ((j * t.w + i) * 4) as usize;
            for (c, v) in c.iter_mut().zip(&t.px[p..]) { *c += *v as u32 }
            n += 1;
        } }
        let o = ((y * rw + x) * 4) as usize;
        for (o, c) in r.px[o..o + 3].iter_mut().zip(c) { *o = (c / n) as u8 }
    } }
    r
}
