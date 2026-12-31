//! The little drawing the capture path needs: scale, cursor, colour conversion.
use crate::common::Image;
use crate::log;
use crate::common::Hr;
use std::ffi::c_void;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::*;

/// Names the step in the log when it fails.
pub trait At { fn at(self, what: &str) -> Self; }
impl<T> At for Result<T> { fn at(self, what: &str) -> Self { if let Err(e) = &self { log!("video: {what} -> {}", Hr(e)) } self } }
/// Calls something that returns an object through a pointer.
pub fn made<T>(f: impl FnOnce(Option<*mut Option<T>>) -> Result<()>) -> Result<T> { let mut o = None; f(Some(&mut o))?; o.ok_or(E_POINTER.into()) }

#[repr(C)]
#[derive(Default)]
pub struct Consts { src_size: [f32; 2], inv_src: [f32; 2], rect: [f32; 4], hdr_scale: f32, sharp: f32, step: [f32; 2] }
pub struct Tex { pub t: ID3D11Texture2D, pub srv: ID3D11ShaderResourceView, rtv: Option<ID3D11RenderTargetView> }
impl Tex { pub fn target(&self) -> &ID3D11RenderTargetView { self.rtv.as_ref().unwrap() } }
/// The mouse pointer: `pos` is its top left corner on the screen being recorded.
#[derive(Default)]
pub struct Cursor { pub normal: Option<Tex>, pub invert: Option<Tex>, pub w: i32, pub h: i32, pub visible: bool, pub pos: POINT, /** The point in it that points */ pub hot: POINT }

#[derive(Clone, Copy)]
pub enum Shader { Scale, Y, Uv }
pub struct Gpu {
    pub dev: ID3D11Device, pub ctx: ID3D11DeviceContext,
    vs_full: ID3D11VertexShader, vs_quad: ID3D11VertexShader, ps_scale: ID3D11PixelShader, ps_copy: ID3D11PixelShader, ps_y: ID3D11PixelShader, ps_uv: ID3D11PixelShader,
    samp: [Option<ID3D11SamplerState>; 1], cb: [Option<ID3D11Buffer>; 1], blend_alpha: ID3D11BlendState, blend_invert: ID3D11BlendState, raster: ID3D11RasterizerState,
}
macro_rules! shader { ($n:literal) => { include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/obj/", $n, ".cso")) } }
pub fn texture_desc(f: DXGI_FORMAT, w: i32, h: i32, bind: D3D11_BIND_FLAG) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC { Width: w as u32, Height: h as u32, MipLevels: 1, ArraySize: 1, Format: f, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: bind.0 as u32, CPUAccessFlags: 0, MiscFlags: 0 }
}
const BLACK: [f32; 4] = [0., 0., 0., 1.];
const BGRA: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;

impl Gpu {
    pub fn new(ad: &IDXGIAdapter1) -> Result<Self> { unsafe {
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(ad, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).at("D3D11CreateDevice")?;
        let (dev, ctx) = (dev.ok_or(E_POINTER)?, ctx.ok_or(E_POINTER)?);
        if let Ok(m) = ctx.cast::<ID3D11Multithread>() { _ = m.SetMultithreadProtected(true) }
        // Keep our tiny workload from starving while a game has the GPU at 99 %.
        if let Ok(d) = dev.cast::<IDXGIDevice>() { _ = d.SetGPUThreadPriority(7).at("gpu priority") }
        let vs = |b: &[u8]| made(|o| dev.CreateVertexShader(b, None, o)).at("CreateVertexShader");
        let ps = |b: &[u8]| made(|o| dev.CreatePixelShader(b, None, o)).at("CreatePixelShader");
        let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
        let sd = D3D11_SAMPLER_DESC { Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR, AddressU: clamp, AddressV: clamp, AddressW: clamp, MipLODBias: 0., MaxAnisotropy: 1, ComparisonFunc: D3D11_COMPARISON_NEVER, BorderColor: [1.; 4], MinLOD: f32::MIN, MaxLOD: f32::MAX };
        let bd = D3D11_BUFFER_DESC { ByteWidth: size_of::<Consts>() as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
        let rd = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
        let blend = |src, dst| {
            let one = D3D11_RENDER_TARGET_BLEND_DESC { BlendEnable: true.into(), SrcBlend: src, DestBlend: dst, BlendOp: D3D11_BLEND_OP_ADD, SrcBlendAlpha: D3D11_BLEND_ONE, DestBlendAlpha: D3D11_BLEND_ZERO, BlendOpAlpha: D3D11_BLEND_OP_ADD, RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8 };
            made(|o| dev.CreateBlendState(&D3D11_BLEND_DESC { RenderTarget: [one; 8], ..Default::default() }, o)).at("CreateBlendState")
        };
        Ok(Self {
            vs_full: vs(shader!("vs_full"))?, vs_quad: vs(shader!("vs_quad"))?, ps_scale: ps(shader!("ps_scale"))?, ps_copy: ps(shader!("ps_copy"))?, ps_y: ps(shader!("ps_y"))?, ps_uv: ps(shader!("ps_uv"))?,
            samp: [Some(made(|o| dev.CreateSamplerState(&sd, o)).at("CreateSamplerState")?)], cb: [Some(made(|o| dev.CreateBuffer(&bd, None, o)).at("CreateBuffer")?)], raster: made(|o| dev.CreateRasterizerState(&rd, o)).at("CreateRasterizerState")?,
            blend_alpha: blend(D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA)?, blend_invert: blend(D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_COLOR)?, dev, ctx,
        })
    } }
    /// Something to draw into, or, with `data`, a picture (4 bytes per pixel).
    pub fn texture(&self, w: i32, h: i32, data: Option<&[u32]>) -> Result<Tex> { unsafe {
        let d = texture_desc(BGRA, w, h, D3D11_BIND_SHADER_RESOURCE | if data.is_some() { D3D11_BIND_FLAG(0) } else { D3D11_BIND_RENDER_TARGET });
        let sd = data.map(|p| D3D11_SUBRESOURCE_DATA { pSysMem: p.as_ptr() as _, SysMemPitch: w as u32 * 4, SysMemSlicePitch: 0 });
        let t = made(|o| self.dev.CreateTexture2D(&d, sd.as_ref().map(|s| s as *const _), o)).at("CreateTexture2D")?;
        let srv = made(|o| self.dev.CreateShaderResourceView(&t, None, o)).at("CreateShaderResourceView")?;
        let rtv = if data.is_none() { Some(made(|o| self.dev.CreateRenderTargetView(&t, None, o)).at("CreateRenderTargetView")?) } else { None };
        if let Some(r) = &rtv { self.ctx.ClearRenderTargetView(r, &BLACK) }
        Ok(Tex { t, srv, rtv })
    } }
    /// Where the CPU can read a picture from.
    pub fn staging(&self, w: i32, h: i32) -> Result<ID3D11Texture2D> {
        let d = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..texture_desc(BGRA, w, h, D3D11_BIND_FLAG(0)) };
        made(|o| unsafe { self.dev.CreateTexture2D(&d, None, o) }).at("CreateTexture2D")
    }
    pub fn read(&self, t: &ID3D11Texture2D, w: i32, h: i32) -> Option<Image> { unsafe {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx.Map(t, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
        let row = w as usize * 4;
        let mut px = Vec::with_capacity(row * h as usize);
        for y in 0..h as usize { px.extend_from_slice(std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row)) }
        self.ctx.Unmap(t, 0);
        Some(Image { w, h, px })
    } }
    pub fn unbind(&self) { unsafe { self.ctx.OMSetRenderTargets(None, None) } }

    fn paint(&self, rt: &ID3D11RenderTargetView, at: [f32; 4], vs: &ID3D11VertexShader, ps: &ID3D11PixelShader, src: &ID3D11ShaderResourceView, c: &Consts, verts: u32, blend: Option<&ID3D11BlendState>) { unsafe {
        let x = &self.ctx;
        x.PSSetShaderResources(0, Some(&[None]));
        x.OMSetRenderTargets(Some(&[Some(rt.clone())]), None);
        x.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: at[0], TopLeftY: at[1], Width: at[2], Height: at[3], MinDepth: 0., MaxDepth: 1. }]));
        x.UpdateSubresource(self.cb[0].as_ref().unwrap(), 0, None, c as *const _ as *const c_void, 0, 0);
        x.VSSetShader(vs, None); x.PSSetShader(ps, None);
        x.VSSetConstantBuffers(0, Some(&self.cb)); x.PSSetConstantBuffers(0, Some(&self.cb));
        x.PSSetSamplers(0, Some(&self.samp)); x.PSSetShaderResources(0, Some(&[Some(src.clone())]));
        x.OMSetBlendState(blend, None, u32::MAX); x.RSSetState(&self.raster);
        x.IASetPrimitiveTopology(if verts == 3 { D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST } else { D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP });
        x.Draw(verts, 0);
    } }
    /// Fills all of `rt` from `src`, one to one or as colour planes.
    pub fn convert(&self, rt: &ID3D11RenderTargetView, w: f32, h: f32, ps: Shader, src: &ID3D11ShaderResourceView, c: &Consts) {
        self.paint(rt, [0., 0., w, h], &self.vs_full, match ps { Shader::Scale => &self.ps_scale, Shader::Y => &self.ps_y, Shader::Uv => &self.ps_uv }, src, c, 3, None)
    }
    /// A small copy, averaged over a wide box.
    pub fn reduce(&self, to: &Tex, w: i32, h: i32, from: &Tex, sw: i32, sh: i32) {
        let k = sh as f32 / h as f32;
        let c = Consts { src_size: [sw as f32, sh as f32], inv_src: [1. / sw as f32, 1. / sh as f32], step: [k, k], sharp: 2., ..Default::default() };
        self.convert(to.target(), w as f32, h as f32, Shader::Scale, &from.srv, &c)
    }
    /// Where a picture sits inside a w x h frame: filling it, or fitted with bars.
    fn place((sw, sh): (i32, i32), w: i32, h: i32, stretch: bool) -> [f32; 4] {
        let (w, h, sw, sh) = (w as f32, h as f32, sw as f32, sh as f32);
        if stretch { return [0., 0., w, h] }
        let k = (w / sw).min(h / sh);
        let (a, b) = ((sw * k).round(), (sh * k).round());
        [((w - a) / 2.).floor(), ((h - b) / 2.).floor(), a, b]
    }
    /// Scales a captured picture into a frame. Returns the size it had.
    pub fn blit(&self, src: &ID3D11Texture2D, to: &Tex, w: i32, h: i32, stretch: bool, sdr_scale: f32) -> Option<(i32, i32)> { unsafe {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        src.GetDesc(&mut d);
        let view = |t: &ID3D11Texture2D| made(|o| self.dev.CreateShaderResourceView(t, None, o));
        let srv = match view(src) { Ok(s) => s, Err(_) => {
            let copy = made(|o| self.dev.CreateTexture2D(&texture_desc(d.Format, d.Width as i32, d.Height as i32, D3D11_BIND_SHADER_RESOURCE), None, o)).ok()?;
            self.ctx.CopyResource(&copy, src);
            view(&copy).ok()?
        } };
        let size = (d.Width as i32, d.Height as i32);
        let f = Self::place(size, w, h, stretch);
        let (sw, sh) = (d.Width as f32, d.Height as f32);
        let (kx, ky) = (f[2] / sw, f[3] / sh);
        let c = Consts {
            src_size: [sw, sh], inv_src: [1. / sw, 1. / sh], step: [1. / kx, 1. / ky], rect: [0.; 4],
            sharp: if kx == 1. && ky == 1. { 0. } else if kx.min(ky) > 0.55 { 1. } else { 2. }, hdr_scale: if d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT { sdr_scale } else { 0. },
        };
        if f[2] < w as f32 || f[3] < h as f32 { self.ctx.ClearRenderTargetView(to.target(), &BLACK) }
        self.paint(to.target(), f, &self.vs_full, &self.ps_scale, &srv, &c, 3, None);
        Some(size)
    } }
    pub fn draw_cursor(&self, cur: &Cursor, to: &Tex, w: i32, h: i32, stretch: bool, src: (i32, i32)) {
        let f = Self::place(src, w, h, stretch);
        let (kx, ky, fw, fh) = (f[2] / src.0 as f32, f[3] / src.1 as f32, w as f32, h as f32);
        let c = Consts { rect: [(f[0] + cur.pos.x as f32 * kx) / fw * 2. - 1., 1. - (f[1] + cur.pos.y as f32 * ky) / fh * 2., cur.w as f32 * kx / fw * 2., cur.h as f32 * ky / fh * 2.], ..Default::default() };
        for (t, b) in [(&cur.normal, &self.blend_alpha), (&cur.invert, &self.blend_invert)] {
            if let Some(t) = t { self.paint(to.target(), [0., 0., fw, fh], &self.vs_quad, &self.ps_copy, &t.srv, &c, 4, Some(b)) }
        }
    }
}
