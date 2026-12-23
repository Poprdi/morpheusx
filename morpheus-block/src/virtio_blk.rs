//! VirtIO block device driver.
//!
//! Provides block I/O for ISO persistence via VirtIO-blk.
//!
//! # Architecture
//!
//! VirtIO-blk uses a single virtqueue for all I/O operations.
//! Each request is a 3-descriptor chain:
//!   1. Request header (16 bytes): type, reserved, sector
//!   2. Data buffer: read/write data
//!   3. Status byte: completion status

use crate::block_traits::{
    BlockCompletion, BlockDeviceInfo, BlockDriver, BlockDriverInit, BlockError,
};
use core::ptr;
use morpheus_virtio::transport::VirtioTransport;
use morpheus_virtio::types::VirtqueueState;

extern "win64" {
    fn asm_virtio_blk_read_capacity(mmio_base: u64) -> u64;
    fn asm_virtio_blk_read_blk_size(mmio_base: u64) -> u32;
    fn asm_virtio_blk_submit_read(
        vq: *mut VirtqueueState,
        sector: u64,
        data_buf_phys: u64,
        num_sectors: u64,
        header_buf_phys: u64,
        status_buf_phys: u64,
        desc_idx: u16,
    ) -> u32;
    fn asm_virtio_blk_submit_write(
        vq: *mut VirtqueueState,
        sector: u64,
        data_buf_phys: u64,
        num_sectors: u64,
        header_buf_phys: u64,
        status_buf_phys: u64,
        desc_idx: u16,
    ) -> u32;
    fn asm_virtio_blk_submit_flush(
        vq: *mut VirtqueueState,
        header_buf_phys: u64,
        status_buf_phys: u64,
        desc_idx: u16,
    ) -> u32;
    fn asm_virtio_blk_poll_complete(vq: *mut VirtqueueState, result: *mut BlkPollResult) -> u32;
    #[allow(dead_code)]
    fn asm_virtio_blk_notify(vq: *mut VirtqueueState);
}

// Use existing VirtIO init functions
extern "win64" {
    #[allow(dead_code)]
    fn asm_virtio_reset(mmio_base: u64) -> u32;
    fn asm_virtio_set_status(mmio_base: u64, status: u8);
    fn asm_virtio_get_status(mmio_base: u64) -> u8;
    fn asm_virtio_read_features(mmio_base: u64) -> u64;
    fn asm_virtio_write_features(mmio_base: u64, features: u64);
    fn asm_virtio_setup_queue(
        mmio_base: u64,
        queue_idx: u32,
        desc_phys: u64,
        avail_phys: u64,
        used_phys: u64,
        queue_size: u32,
    ) -> u32;
}

/// Result from asm_virtio_blk_poll_complete
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BlkPollResult {
    pub desc_idx: u16,
    pub status: u8,
    pub _pad: u8,
    pub bytes_written: u32,
}

/// VirtIO-blk request header (16 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VirtioBlkReqHeader {
    /// Request type: 0=read, 1=write, 4=flush
    pub req_type: u32,
    /// Reserved
    pub reserved: u32,
    /// Starting sector
    pub sector: u64,
}

impl VirtioBlkReqHeader {
    pub const TYPE_IN: u32 = 0; // Read
    pub const TYPE_OUT: u32 = 1; // Write
    pub const TYPE_FLUSH: u32 = 4;
}

/// Status codes
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// VirtIO status bits
const VIRTIO_STATUS_ACKNOWLEDGE: u8 = 0x01;
const VIRTIO_STATUS_DRIVER: u8 = 0x02;
const VIRTIO_STATUS_FEATURES_OK: u8 = 0x08;
const VIRTIO_STATUS_DRIVER_OK: u8 = 0x04;
const VIRTIO_STATUS_FAILED: u8 = 0x80;

/// VirtIO-blk feature bits
const VIRTIO_F_VERSION_1: u64 = 1 << 32;
#[allow(dead_code)]
const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
#[allow(dead_code)]
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;

/// Required features
const REQUIRED_FEATURES: u64 = VIRTIO_F_VERSION_1;

/// Desired features
const DESIRED_FEATURES: u64 = VIRTIO_BLK_F_BLK_SIZE | VIRTIO_BLK_F_FLUSH;

/// VirtIO-blk driver configuration.
#[derive(Debug, Clone)]
pub struct VirtioBlkConfig {
    /// Queue size (number of descriptors)
    pub queue_size: u16,
    /// Physical address of descriptor table
    pub desc_phys: u64,
    /// Physical address of available ring
    pub avail_phys: u64,
    /// Physical address of used ring
    pub used_phys: u64,
    /// Physical address of request headers (one per descriptor/3)
    pub headers_phys: u64,
    /// Physical address of status bytes (one per descriptor/3)
    pub status_phys: u64,
    /// CPU pointer to headers
    pub headers_cpu: u64,
    /// CPU pointer to status bytes
    pub status_cpu: u64,
    /// Physical address for notify MMIO (legacy) or computed from transport (PCI Modern)
    pub notify_addr: u64,
    /// Transport type: 0=MMIO, 1=PCI Modern
    pub transport_type: u8,
}

/// Initialization errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtioBlkInitError {
    /// Device reset failed
    ResetFailed,
    /// Feature negotiation failed
    FeatureNegotiationFailed,
    /// Queue setup failed
    QueueSetupFailed,
    /// Device reported failure
    DeviceFailed,
    /// Invalid configuration
    InvalidConfig,
    /// Transport error (from VirtioInitError)
    TransportError,
}

// NOTE: The previous `impl From<super::virtio::init::VirtioInitError> for
// VirtioBlkInitError` was removed in Wave 4 — that source enum lived in the
// monolithic `network/` crate's NIC virtio module. The block-side path does
// its own VirtIO init inline (see `new()` / `new_pci_modern()` below).
//
// `VirtioTransport::setup_queue()` (in `morpheus-virtio`) returns
// `VirtioTransportError`; we collapse those into `VirtioBlkInitError` so the
// `?` operator works in `new_pci_modern()`.
impl From<morpheus_virtio::transport::VirtioTransportError> for VirtioBlkInitError {
    fn from(err: morpheus_virtio::transport::VirtioTransportError) -> Self {
        use morpheus_virtio::transport::VirtioTransportError as E;
        match err {
            E::QueueSetupFailed => VirtioBlkInitError::QueueSetupFailed,
        }
    }
}

/// Track in-flight request.
#[derive(Debug, Clone, Copy, Default)]
#[allow(dead_code)]
struct InFlightRequest {
    /// Caller's request ID
    request_id: u32,
    /// First descriptor index (head of 3-chain)
    desc_idx: u16,
    /// Is this slot in use?
    active: bool,
}

/// Maximum in-flight requests (queue_size / 3 since each request uses 3 descriptors)
const MAX_IN_FLIGHT: usize = 32;

/// Request id reserved for the driver's own synchronous flush.
const FLUSH_REQUEST_ID: u32 = u32::MAX;

/// Upper bound on a flush when the TSC rate is unknown (`tsc_freq == 0`).
const FLUSH_SPIN_LIMIT: u64 = 1 << 36;

/// Logical geometry from the config space. `capacity` is always in 512-byte
/// units and so is the request `sector` field (VirtIO 1.2 §5.2.4, §5.2.6),
/// whatever `blk_size` is. Returns `(logical_blocks, block_size, units)` with
/// `units` 512-byte sectors per logical block, or `None` for a block size the
/// adapter cannot address (not a power of two in 512..=64 KiB).
pub fn logical_geometry(capacity_512: u64, blk_size: u32) -> Option<(u64, u32, u32)> {
    if !(512..=65536).contains(&blk_size) || !blk_size.is_power_of_two() {
        return None;
    }
    let units = blk_size / 512;
    Some((capacity_512 / units as u64, blk_size, units))
}

/// VirtIO block device driver.
#[allow(dead_code)]
pub struct VirtioBlkDriver {
    /// MMIO base address (legacy) or common_cfg (PCI Modern)
    mmio_base: u64,
    /// Transport handle for device operations
    transport: VirtioTransport,
    /// Negotiated features
    features: u64,
    /// Device info
    info: BlockDeviceInfo,
    /// Virtqueue state
    queue: VirtqueueState,
    /// In-flight requests
    in_flight: [InFlightRequest; MAX_IN_FLIGHT],
    /// Next free descriptor set (each request uses 3)
    next_desc_set: u16,
    /// Headers CPU pointer (for writing request headers)
    headers_cpu: *mut VirtioBlkReqHeader,
    /// Status CPU pointer (for reading completion status)
    status_cpu: *mut u8,
    /// Headers physical/bus address (for DMA descriptors)
    headers_phys: u64,
    /// Status physical/bus address (for DMA descriptors)
    status_phys: u64,
    /// 512-byte request sectors per logical block.
    units_per_block: u32,
    /// TSC ticks per second for the flush timeout; 0 = unknown.
    tsc_freq: u64,
}

impl VirtioBlkDriver {
    /// Create and initialize VirtIO-blk driver.
    ///
    /// # Safety
    /// - `mmio_base` must be valid VirtIO-blk MMIO address
    /// - `config` must contain valid physical addresses
    pub unsafe fn new(mmio_base: u64, config: VirtioBlkConfig) -> Result<Self, VirtioBlkInitError> {
        // Validate config
        if config.queue_size < 3 || config.queue_size > 256 {
            return Err(VirtioBlkInitError::InvalidConfig);
        }

        asm_virtio_set_status(mmio_base, 0);

        // Wait for reset (simple spin - bounded)
        for _ in 0..1_000_000 {
            if asm_virtio_get_status(mmio_base) == 0 {
                break;
            }
            core::hint::spin_loop();
        }

        if asm_virtio_get_status(mmio_base) != 0 {
            return Err(VirtioBlkInitError::ResetFailed);
        }

        asm_virtio_set_status(mmio_base, VIRTIO_STATUS_ACKNOWLEDGE);

        asm_virtio_set_status(mmio_base, VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER);

        let device_features = asm_virtio_read_features(mmio_base);

        if device_features & REQUIRED_FEATURES != REQUIRED_FEATURES {
            asm_virtio_set_status(mmio_base, VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::FeatureNegotiationFailed);
        }

        let our_features = REQUIRED_FEATURES | (DESIRED_FEATURES & device_features);
        asm_virtio_write_features(mmio_base, our_features);

        asm_virtio_set_status(
            mmio_base,
            VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_FEATURES_OK,
        );

        // Verify features accepted
        let status = asm_virtio_get_status(mmio_base);
        if status & VIRTIO_STATUS_FEATURES_OK == 0 {
            asm_virtio_set_status(mmio_base, VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::FeatureNegotiationFailed);
        }

        let result = asm_virtio_setup_queue(
            mmio_base,
            0, // queue index
            config.desc_phys,
            config.avail_phys,
            config.used_phys,
            config.queue_size as u32,
        );

        if result != 0 {
            asm_virtio_set_status(mmio_base, VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::QueueSetupFailed);
        }

        asm_virtio_set_status(
            mmio_base,
            VIRTIO_STATUS_ACKNOWLEDGE
                | VIRTIO_STATUS_DRIVER
                | VIRTIO_STATUS_FEATURES_OK
                | VIRTIO_STATUS_DRIVER_OK,
        );

        let capacity = asm_virtio_blk_read_capacity(mmio_base);
        let blk_size = if our_features & VIRTIO_BLK_F_BLK_SIZE != 0 {
            asm_virtio_blk_read_blk_size(mmio_base)
        } else {
            512
        };
        let Some((total_sectors, sector_size, units_per_block)) =
            logical_geometry(capacity, blk_size)
        else {
            asm_virtio_set_status(mmio_base, VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::InvalidConfig);
        };
        let read_only = device_features & VIRTIO_BLK_F_RO != 0;

        let info = BlockDeviceInfo {
            total_sectors,
            sector_size,
            max_sectors_per_request: 128, // Conservative default
            read_only,
        };

        // Build queue state
        let queue = VirtqueueState {
            desc_base: config.desc_phys,
            avail_base: config.avail_phys,
            used_base: config.used_phys,
            queue_size: config.queue_size,
            queue_index: 0,
            _pad: 0,
            notify_addr: config.notify_addr,
            last_used_idx: 0,
            next_avail_idx: 0,
            _pad2: 0,
            desc_cpu_ptr: 0, // Not needed for blk
            buffer_cpu_base: 0,
            buffer_bus_base: 0,
            buffer_size: 0,
            buffer_count: 0,
        };

        Ok(Self {
            mmio_base,
            transport: VirtioTransport::mmio(mmio_base),
            features: our_features,
            info,
            queue,
            in_flight: [InFlightRequest::default(); MAX_IN_FLIGHT],
            next_desc_set: 0,
            headers_cpu: config.headers_cpu as *mut VirtioBlkReqHeader,
            status_cpu: config.status_cpu as *mut u8,
            headers_phys: config.headers_phys,
            status_phys: config.status_phys,
            units_per_block,
            tsc_freq: 0,
        })
    }

    /// Create and initialize VirtIO-blk driver using transport abstraction.
    ///
    /// This supports both MMIO (legacy) and PCI Modern transports.
    ///
    /// # Safety
    /// - Transport addresses must be valid
    /// - `config` must contain valid physical addresses
    pub unsafe fn new_with_transport(
        transport: VirtioTransport,
        config: VirtioBlkConfig,
        tsc_freq: u64,
    ) -> Result<Self, VirtioBlkInitError> {
        // Validate config
        if config.queue_size < 3 || config.queue_size > 256 {
            return Err(VirtioBlkInitError::InvalidConfig);
        }

        let base = transport.base;

        transport.set_status(0);

        // Wait for reset (simple spin - bounded)
        for _ in 0..1_000_000 {
            if transport.get_status() == 0 {
                break;
            }
            core::hint::spin_loop();
        }

        if transport.get_status() != 0 {
            return Err(VirtioBlkInitError::ResetFailed);
        }

        transport.set_status(VIRTIO_STATUS_ACKNOWLEDGE);

        transport.set_status(VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER);

        let device_features = transport.read_features();

        if device_features & REQUIRED_FEATURES != REQUIRED_FEATURES {
            transport.set_status(VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::FeatureNegotiationFailed);
        }

        let our_features = REQUIRED_FEATURES | (DESIRED_FEATURES & device_features);
        transport.write_features(our_features);

        transport.set_status(
            VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_FEATURES_OK,
        );

        // Verify features accepted
        let status = transport.get_status();
        if status & VIRTIO_STATUS_FEATURES_OK == 0 {
            transport.set_status(VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::FeatureNegotiationFailed);
        }

        let notify_addr = transport.setup_queue(
            0, // queue index
            config.desc_phys,
            config.avail_phys,
            config.used_phys,
            config.queue_size,
        )?;

        transport.set_status(
            VIRTIO_STATUS_ACKNOWLEDGE
                | VIRTIO_STATUS_DRIVER
                | VIRTIO_STATUS_FEATURES_OK
                | VIRTIO_STATUS_DRIVER_OK,
        );

        let capacity = transport.read_blk_capacity();
        let blk_size = if our_features & VIRTIO_BLK_F_BLK_SIZE != 0 {
            transport.read_blk_size()
        } else {
            512
        };
        let Some((total_sectors, sector_size, units_per_block)) =
            logical_geometry(capacity, blk_size)
        else {
            transport.set_status(VIRTIO_STATUS_FAILED);
            return Err(VirtioBlkInitError::InvalidConfig);
        };
        let read_only = device_features & VIRTIO_BLK_F_RO != 0;

        let info = BlockDeviceInfo {
            total_sectors,
            sector_size,
            max_sectors_per_request: 128, // Conservative default
            read_only,
        };

        // Build queue state
        let queue = VirtqueueState {
            desc_base: config.desc_phys,
            avail_base: config.avail_phys,
            used_base: config.used_phys,
            queue_size: config.queue_size,
            queue_index: 0,
            _pad: 0,
            notify_addr,
            last_used_idx: 0,
            next_avail_idx: 0,
            _pad2: 0,
            desc_cpu_ptr: 0, // Not needed for blk
            buffer_cpu_base: 0,
            buffer_bus_base: 0,
            buffer_size: 0,
            buffer_count: 0,
        };

        Ok(Self {
            mmio_base: base,
            transport,
            features: our_features,
            info,
            queue,
            in_flight: [InFlightRequest::default(); MAX_IN_FLIGHT],
            next_desc_set: 0,
            headers_cpu: config.headers_cpu as *mut VirtioBlkReqHeader,
            status_cpu: config.status_cpu as *mut u8,
            headers_phys: config.headers_phys,
            status_phys: config.status_phys,
            units_per_block,
            tsc_freq,
        })
    }

    /// Allocate a descriptor set (3 consecutive descriptors).
    fn alloc_desc_set(&mut self) -> Option<(u16, u32)> {
        // Find free slot in in_flight
        for (slot_idx, slot) in self.in_flight.iter_mut().enumerate() {
            if !slot.active {
                let desc_idx = (slot_idx * 3) as u16;
                return Some((desc_idx, slot_idx as u32));
            }
        }
        None
    }

    /// Get header physical address for a descriptor set.
    fn header_phys(&self, slot_idx: usize) -> u64 {
        // Use physical address for DMA - device needs bus address, not CPU pointer
        self.headers_phys + (slot_idx * core::mem::size_of::<VirtioBlkReqHeader>()) as u64
    }

    /// Get status physical address for a descriptor set.
    fn status_phys(&self, slot_idx: usize) -> u64 {
        // Use physical address for DMA - device needs bus address, not CPU pointer
        self.status_phys + slot_idx as u64
    }

    /// Read status byte for a slot.
    fn read_status(&self, slot_idx: usize) -> u8 {
        // SAFETY: slot_idx < MAX_IN_FLIGHT (in_flight is indexed by it); status_cpu spans MAX_IN_FLIGHT bytes of the driver's owned DMA region.
        unsafe { ptr::read_volatile(self.status_cpu.add(slot_idx)) }
    }
}

impl BlockDriver for VirtioBlkDriver {
    fn info(&self) -> BlockDeviceInfo {
        self.info
    }

    fn can_submit(&self) -> bool {
        // Check if we have a free descriptor set
        self.in_flight.iter().any(|s| !s.active)
    }

    fn submit_read(
        &mut self,
        sector: u64,
        buffer_phys: u64,
        num_sectors: u32,
        request_id: u32,
    ) -> Result<(), BlockError> {
        // Validate
        if sector + num_sectors as u64 > self.info.total_sectors {
            return Err(BlockError::InvalidSector);
        }

        // Allocate descriptor set
        let (desc_idx, slot_idx) = self.alloc_desc_set().ok_or(BlockError::QueueFull)?;

        // Write header
        let header = VirtioBlkReqHeader {
            req_type: VirtioBlkReqHeader::TYPE_IN,
            reserved: 0,
            sector,
        };
        // SAFETY: slot_idx came from alloc_desc_set() (< MAX_IN_FLIGHT); headers_cpu spans MAX_IN_FLIGHT headers of the driver's owned DMA region.
        unsafe {
            ptr::write_volatile(self.headers_cpu.add(slot_idx as usize), header);
        }

        // Initialize status
        // SAFETY: slot_idx < MAX_IN_FLIGHT; status_cpu spans MAX_IN_FLIGHT bytes of the driver's owned DMA region.
        unsafe {
            ptr::write_volatile(self.status_cpu.add(slot_idx as usize), 0xFF);
        }

        // Submit via ASM
        // SAFETY: self.queue is the driver's live VirtqueueState; desc_idx/slot_idx came from alloc_desc_set(); buffer_phys/num_sectors are caller-validated against total_sectors above; header/status phys addrs match the just-written DMA slots.
        let result = unsafe {
            asm_virtio_blk_submit_read(
                &mut self.queue,
                sector * self.units_per_block as u64,
                buffer_phys,
                num_sectors as u64 * self.units_per_block as u64,
                self.header_phys(slot_idx as usize),
                self.status_phys(slot_idx as usize),
                desc_idx,
            )
        };

        if result != 0 {
            return Err(BlockError::QueueFull);
        }

        // Track in-flight
        self.in_flight[slot_idx as usize] = InFlightRequest {
            request_id,
            desc_idx,
            active: true,
        };

        Ok(())
    }

    fn submit_write(
        &mut self,
        sector: u64,
        buffer_phys: u64,
        num_sectors: u32,
        request_id: u32,
    ) -> Result<(), BlockError> {
        // Check read-only
        if self.info.read_only {
            return Err(BlockError::ReadOnly);
        }

        // Validate
        if sector + num_sectors as u64 > self.info.total_sectors {
            return Err(BlockError::InvalidSector);
        }

        // Allocate descriptor set
        let (desc_idx, slot_idx) = self.alloc_desc_set().ok_or(BlockError::QueueFull)?;

        // Write header
        let header = VirtioBlkReqHeader {
            req_type: VirtioBlkReqHeader::TYPE_OUT,
            reserved: 0,
            sector,
        };
        // SAFETY: slot_idx came from alloc_desc_set() (< MAX_IN_FLIGHT); headers_cpu spans MAX_IN_FLIGHT headers of the driver's owned DMA region.
        unsafe {
            ptr::write_volatile(self.headers_cpu.add(slot_idx as usize), header);
        }

        // Initialize status
        // SAFETY: slot_idx < MAX_IN_FLIGHT; status_cpu spans MAX_IN_FLIGHT bytes of the driver's owned DMA region.
        unsafe {
            ptr::write_volatile(self.status_cpu.add(slot_idx as usize), 0xFF);
        }

        // Submit via ASM
        // SAFETY: self.queue is the driver's live VirtqueueState; desc_idx/slot_idx came from alloc_desc_set(); buffer_phys/num_sectors are caller-validated against total_sectors above; header/status phys addrs match the just-written DMA slots.
        let result = unsafe {
            asm_virtio_blk_submit_write(
                &mut self.queue,
                sector * self.units_per_block as u64,
                buffer_phys,
                num_sectors as u64 * self.units_per_block as u64,
                self.header_phys(slot_idx as usize),
                self.status_phys(slot_idx as usize),
                desc_idx,
            )
        };

        if result != 0 {
            return Err(BlockError::QueueFull);
        }

        // Track in-flight
        self.in_flight[slot_idx as usize] = InFlightRequest {
            request_id,
            desc_idx,
            active: true,
        };

        Ok(())
    }

    fn poll_completion(&mut self) -> Option<BlockCompletion> {
        let mut result = BlkPollResult::default();

        // SAFETY: self.queue is the driver's live VirtqueueState; result is a valid, live local BlkPollResult.
        let has_completion = unsafe { asm_virtio_blk_poll_complete(&mut self.queue, &mut result) };

        if has_completion == 0 {
            return None;
        }

        // Find matching in-flight request
        let slot_idx = (result.desc_idx / 3) as usize;
        if slot_idx >= MAX_IN_FLIGHT {
            return None;
        }

        if !self.in_flight[slot_idx].active {
            return None;
        }

        let status = self.read_status(slot_idx);

        let in_flight = &mut self.in_flight[slot_idx];
        let request_id = in_flight.request_id;
        in_flight.active = false;

        let completion = BlockCompletion {
            request_id,
            status,
            bytes_transferred: result.bytes_written,
        };

        Some(completion)
    }

    fn notify(&mut self) {
        // Use transport-aware notify (handles MMIO vs PCI Modern differences)
        self.transport.notify_queue(0); // queue 0 for VirtIO-blk
    }

    /// Durability barrier: `Ok` only once every write completed before the call
    /// is on stable storage (VirtIO 1.2 §5.2.6.2). FLUSH is negotiated whenever
    /// offered (the device may then cache writes); a device that does not offer
    /// it promises nothing about completed writes, so durability is `Unsupported`.
    fn flush(&mut self) -> Result<(), BlockError> {
        if self.features & VIRTIO_BLK_F_FLUSH == 0 {
            return Err(BlockError::Unsupported);
        }
        let (desc_idx, slot_idx) = self.alloc_desc_set().ok_or(BlockError::QueueFull)?;
        let slot = slot_idx as usize;
        // SAFETY: slot < MAX_IN_FLIGHT; status_cpu spans MAX_IN_FLIGHT bytes of the driver's owned DMA region.
        unsafe { ptr::write_volatile(self.status_cpu.add(slot), 0xFF) };
        // SAFETY: self.queue is the driver's live VirtqueueState; desc_idx/slot came from
        // alloc_desc_set(); the header/status phys addrs are this slot's DMA slots.
        let queued = unsafe {
            asm_virtio_blk_submit_flush(
                &mut self.queue,
                self.header_phys(slot),
                self.status_phys(slot),
                desc_idx,
            )
        };
        if queued != 0 {
            return Err(BlockError::QueueFull);
        }
        self.in_flight[slot] = InFlightRequest {
            request_id: FLUSH_REQUEST_ID,
            desc_idx,
            active: true,
        };
        self.notify();

        let limit = if self.tsc_freq != 0 {
            self.tsc_freq.saturating_mul(30)
        } else {
            FLUSH_SPIN_LIMIT
        };
        // SAFETY: RDTSC has no memory effects.
        let start = unsafe { core::arch::x86_64::_rdtsc() };
        loop {
            if let Some(c) = self.poll_completion() {
                if c.request_id == FLUSH_REQUEST_ID {
                    return if c.status == VIRTIO_BLK_S_OK {
                        Ok(())
                    } else {
                        Err(BlockError::IoError)
                    };
                }
            }
            // SAFETY: RDTSC has no memory effects.
            if unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(start) > limit {
                return Err(BlockError::Timeout);
            }
            core::hint::spin_loop();
        }
    }
}

impl BlockDriverInit for VirtioBlkDriver {
    type Error = VirtioBlkInitError;
    type Config = VirtioBlkConfig;

    fn supported_vendors() -> &'static [u16] {
        &[0x1AF4] // VirtIO vendor
    }

    fn supported_devices() -> &'static [u16] {
        &[0x1001, 0x1042] // virtio-blk legacy and modern
    }

    // SAFETY: delegates to Self::new, whose contract (mmio_base is valid VirtIO-blk MMIO, config has valid physical addresses) is the caller's obligation per BlockDriverInit::create's doc.
    unsafe fn create(mmio_base: u64, config: Self::Config) -> Result<Self, Self::Error> {
        Self::new(mmio_base, config)
    }
}

// SAFETY: VirtioBlkDriver holds only raw pointers/addresses into its own owned MMIO and DMA
// regions; construction hands off exclusive ownership to the kernel's single driver instance,
// and this bring-up is single-threaded so no other owner can access the device concurrently.
unsafe impl Send for VirtioBlkDriver {}

#[cfg(test)]
mod tests {
    use super::logical_geometry;

    #[test]
    fn capacity_is_converted_from_512_byte_units() {
        // 14 MiB medium: config `capacity` is 28672 512-byte sectors either way.
        assert_eq!(logical_geometry(28672, 512), Some((28672, 512, 1)));
        assert_eq!(logical_geometry(28672, 4096), Some((3584, 4096, 8)));
    }

    #[test]
    fn unaddressable_block_sizes_are_rejected() {
        assert_eq!(logical_geometry(28672, 0), None);
        assert_eq!(logical_geometry(28672, 256), None);
        assert_eq!(logical_geometry(28672, 1536), None);
        assert_eq!(logical_geometry(28672, 1 << 17), None);
    }
}
