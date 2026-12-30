//! Shows the guest's screen straight from the graphics card.

use super::device::Device;
use super::format::Format;
use super::query;
use super::surface::{Order, Surface};
use super::super::surface::Cuboid;
use super::{Renderer, Sub, NONE};
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;
use windows::core::{IUnknown, Interface, Result};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

const BUFFERS: u32 = 3;
/// How many pictures the graphics card may still be drawing while the guest goes on. Without a
/// limit, the guest could give it work for many seconds.
const MOST_UNFINISHED: usize = 2;

type Size = (u32, u32);
/// The size, and the pixels as `Display::present` takes them
type Copy = (Size, Vec<u8>);

/// What a window needs to show the pictures.
pub struct CardScreen {
    content: IDXGISwapChain1,
    wishes: Sender<Sender<Copy>>,
}

/// Windows lets any thread show it. Only the renderer draws into it.
unsafe impl Send for CardScreen {}

impl CardScreen {
    /// The content for a visual of DirectComposition, as large as the guest's screen
    pub fn content(&self) -> IUnknown {
        self.content.clone().into()
    }

    /// Gets what is on the screen now. The renderer needs a moment for that.
    pub fn copy(&self) -> Option<Copy> {
        const PATIENCE: Duration = Duration::from_secs(1);
        let (sender, receiver) = channel();
        self.wishes.send(sender).ok()?;
        receiver.recv_timeout(PATIENCE).ok()
    }
}

pub struct Screen {
    swap_chain: IDXGISwapChain1,
    size: Size,
    /// What is on the guest's screen. Windows takes a copy when it wants the next picture, as the
    /// guest only tells which parts are new.
    picture: Surface,
    is_new: bool,
    unfinished: VecDeque<ID3D11Query>,
    wishes: Receiver<Sender<Copy>>,
}

fn make_picture(size: Size) -> Result<Surface> {
    const WITH_OPACITY: u32 = 141; // The only kind that Windows shows
    let format = Format::of(WITH_OPACITY).ok_or(E_INVALIDARG)?;
    let size = [size.0, size.1, 1];
    let order = Order { format, flags: 0, levels: 1, sides: 1, samples: 1, size, stride: 0 };
    Ok(Surface::new(&order).ok_or(E_INVALIDARG)?)
}

impl Screen {
    pub fn new(device: &Device) -> Result<(Self, CardScreen)> {
        let size = (1, 1); // Until the first picture
        let about = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let swap_chain = unsafe {
            let adapter = device.device.cast::<IDXGIDevice>()?.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            factory.CreateSwapChainForComposition(&device.device, &about, None)?
        };
        let (sender, wishes) = channel();
        let screen = CardScreen { content: swap_chain.clone(), wishes: sender };
        let picture = make_picture(size)?;
        let unfinished = VecDeque::new();
        Ok((Self { swap_chain, size, picture, is_new: false, unfinished, wishes }, screen))
    }

    fn resize(&mut self, size: Size) -> Result<()> {
        if self.size != size {
            self.picture = make_picture(size)?;
            let same = (DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0));
            unsafe { self.swap_chain.ResizeBuffers(0, size.0, size.1, same.0, same.1) }?;
            self.size = size;
        }
        Ok(())
    }

    /// Hands what is new to Windows, which shows it when the monitor refreshes.
    fn present(&mut self, device: &Device) -> Result<()> {
        if self.is_new {
            let picture = self.picture.object(device)?.resource;
            let shown = unsafe {
                let buffer: ID3D11Resource = self.swap_chain.GetBuffer(0)?;
                device.context.CopyResource(&buffer, &picture);
                self.swap_chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT)
            };
            // Windows still needs all pictures. The next time will do.
            self.is_new = shown == DXGI_ERROR_WAS_STILL_DRAWING;
            if !self.is_new {
                shown.ok()?;
                self.wait_for_card(device)?;
            }
        }
        while let Ok(wish) = self.wishes.try_recv() {
            let all = Cuboid::all([self.size.0 as usize, self.size.1 as usize, 1]);
            let mut pixels = Vec::new();
            self.picture.read(device, 0, &all, |_| {
                |_, _, line: &[u8]| {
                    pixels.extend_from_slice(line);
                    true
                }
            })?;
            _ = wish.send((self.size, pixels)); // The window may have given up.
        }
        Ok(())
    }

    fn wait_for_card(&mut self, device: &Device) -> Result<()> {
        let about = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
        let mut query = None;
        unsafe {
            device.device.CreateQuery(&about, Some(&mut query))?;
            let query = query.ok_or(E_FAIL)?;
            device.context.End(&query);
            self.unfinished.push_back(query);
        }
        while self.unfinished.len() > MOST_UNFINISHED {
            if let Some(query) = self.unfinished.pop_front() {
                _ = query::wait(device, &query, size_of::<i32>() as u32); // Rather go on than fail
            }
        }
        Ok(())
    }
}

impl Renderer {
    pub(super) fn offer_screen(&mut self) -> Result<CardScreen> {
        let (screen, offer) = Screen::new(&self.device)?;
        self.screen = Some(screen);
        Ok(offer)
    }

    /// Puts a part of a surface at the same place of a screen of this size. Returns false if the
    /// graphics card does not show the screen.
    pub(super) fn change_screen(&mut self, size: Size, from: Sub, part: &Cuboid) -> Result<bool> {
        let Some(mut screen) = self.screen.take() else { return Ok(false) };
        screen.resize(size)?;
        let all = [size.0 as usize, size.1 as usize, 1];
        let [start, extent] = [part.start, part.size()].map(|sides| sides.map(|val| val as u32));
        if let Some(part) = Cuboid::within(all, start, extent) {
            let about = &self.surfaces[&from.0].about;
            let is_plain = about.format.is_for_screen() && about.samples == 1;
            // The guest cannot name this one.
            let to = (NONE, 0);
            self.surfaces.insert(NONE, screen.picture);
            let done = if is_plain {
                self.copy(from, &part, to, &part)
            } else {
                self.draw(from, part, to, part, false)
            };
            screen.picture = self.surfaces.remove(&NONE).ok_or(E_FAIL)?;
            done?;
            screen.is_new = true;
        }
        self.screen = Some(screen);
        Ok(true)
    }

    pub(super) fn show_screen(&mut self) {
        let Some(screen) = &mut self.screen else { return };
        if let Err(e) = screen.present(&self.device) {
            self.screen = None; // From now on, pictures are copied.
            self.complain(format!("could not show the screen itself: {e}"));
        }
    }
}
