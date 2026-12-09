//! vhost-user backend model: unix-socket control channel,
//! feature negotiation table, virtqueue setup, and backend-side
//! message handlers (the `vhost-user-backend`/`virtiofsd` side of
//! the protocol — complements the frontend view).
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

// ---------- message ids (vhost-user spec) ----------

/// VHOST_USER_* request opcodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VhostUserMsg {
    GetFeatures,
    SetFeatures,
    SetOwner,
    ResetOwner,
    SetMemTable,
    SetVringNum,
    SetVringAddr,
    SetVringBase,
    GetVringBase,
    SetVringCall,
    SetVringKick,
    SetVringErr,
    GetProtocolFeatures,
    SetProtocolFeatures,
    GetQueueNum,
    SetBackendReq,
    CheckDeviceState,
    NegotiateFeatures,
    /// I/O messages beyond this are device-specific.
    Other(u32),
}

impl VhostUserMsg {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::GetFeatures,
            2 => Self::SetFeatures,
            3 => Self::SetOwner,
            4 => Self::ResetOwner,
            5 => Self::SetMemTable,
            6 => Self::SetVringNum,
            7 => Self::SetVringAddr,
            8 => Self::SetVringBase,
            9 => Self::GetVringBase,
            10 => Self::SetVringCall,
            11 => Self::SetVringKick,
            12 => Self::SetVringErr,
            13 => Self::GetProtocolFeatures,
            14 => Self::SetProtocolFeatures,
            15 => Self::GetQueueNum,
            16 => Self::SetBackendReq,
            17 => Self::CheckDeviceState,
            18 => Self::NegotiateFeatures,
            other => Self::Other(other),
        }
    }

    /// Whether the message is a valid standard request.
    pub fn is_standard(self) -> bool {
        !matches!(self, Self::Other(_))
    }
}

// ---------- feature bits ----------

/// VIRTIO feature bits the backend can advertise/support.
pub mod feature {
    pub const VIRTIO_F_NOTIFY_ON_EMPTY: u64 = 1 << 24;
    pub const VIRTIO_F_ANY_LAYOUT: u64 = 1 << 27;
    pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
    pub const VIRTIO_RING_F_EVENT_IDX: u64 = 1 << 29;
    pub const VIRTIO_RING_F_INDIRECT_DESC: u64 = 1 << 28;
    pub const VIRTIO_F_IOMMU_PLATFORM: u64 = 1 << 33;
    pub const VIRTIO_F_RING_PACKED: u64 = 1 << 34;
    pub const VIRTIO_F_ACCESS_PLATFORM: u64 = 1 << 33;
}

/// A feature-bit name table for diagnostics.
pub const KNOWN_FEATURES: &[(u64, &str)] = &[
    (feature::VIRTIO_F_NOTIFY_ON_EMPTY, "notify_on_empty"),
    (feature::VIRTIO_RING_F_INDIRECT_DESC, "indirect_desc"),
    (feature::VIRTIO_RING_F_EVENT_IDX, "event_idx"),
    (feature::VIRTIO_F_ANY_LAYOUT, "any_layout"),
    (feature::VIRTIO_F_VERSION_1, "version_1"),
    (feature::VIRTIO_F_IOMMU_PLATFORM, "iommu_platform"),
    (feature::VIRTIO_F_RING_PACKED, "ring_packed"),
];

/// Decode a feature bitmask into names.
pub fn feature_names(bits: u64) -> Vec<&'static str> {
    KNOWN_FEATURES
        .iter()
        .filter(|(b, _)| bits & b != 0)
        .map(|(_, n)| *n)
        .collect()
}

// ---------- memory table ----------

/// One region of the VHOST_USER_SET_MEM_TABLE payload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemRegion {
    /// Guest physical address.
    pub guest_addr: u64,
    /// Region size.
    pub size: u64,
    /// Userspace virtual address (backend side).
    pub user_addr: u64,
    /// Memory region flags (VHOST_USER_MEM_REGION_TYPE_*).
    pub flags: u64,
}

impl MemRegion {
    pub const SIZE: usize = 32; // 4×u64 on 64-bit

    /// Parse one region from a byte slice (LE).
    pub fn parse(buf: &[u8], off: usize) -> Result<Self, BackendError> {
        if off + Self::SIZE > buf.len() {
            return Err(BackendError::Truncated("mem-region"));
        }
        let g =
            |i: usize| u64::from_le_bytes(buf[off + i * 8..off + i * 8 + 8].try_into().unwrap());
        Ok(Self {
            guest_addr: g(0),
            size: g(1),
            user_addr: g(2),
            flags: g(3),
        })
    }

    /// Serialize to bytes.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        for (i, v) in [self.guest_addr, self.size, self.user_addr, self.flags]
            .iter()
            .enumerate()
        {
            out[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        out
    }
}

// ---------- virtqueue ----------

/// A virtqueue the backend manages.
#[derive(Debug, Clone, Default)]
pub struct VirtQueue {
    /// Queue index.
    pub index: u16,
    /// Configured size (descriptor count).
    pub size: u16,
    /// Guest physical addresses from SET_VRING_*.
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    /// Event-suppression flags (call/kick).
    pub call_enabled: bool,
    pub kick_enabled: bool,
    /// Whether vring base has been set (queue ready).
    pub ready: bool,
}

impl VirtQueue {
    /// Complete setup sequence.
    pub fn mark_ready(&mut self) {
        self.ready =
            self.size > 0 && self.desc_addr != 0 && self.avail_addr != 0 && self.used_addr != 0;
    }
}

// ---------- backend state machine ----------

/// Backend-side connection phases (vhost-user protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendState {
    /// Socket accepted; waiting for feature negotiation.
    Init,
    /// Features negotiated (GET/SET_PROTOCOL_FEATURES + NEGOTIATE).
    FeaturesDone,
    /// Owner set (SET_OWNER), memory table received.
    MemTableSet,
    /// At least one vring configured.
    VringConfigured,
    /// Device live — processing vring I/O.
    Live,
    /// RESET_OWNER received or socket closed.
    Reset,
}

impl BackendState {
    pub fn can_transition_to(self, next: Self) -> bool {
        use BackendState::*;
        matches!(
            (self, next),
            (Init, FeaturesDone)
                | (Init, MemTableSet)
                | (Init, Reset)
                | (FeaturesDone, MemTableSet)
                | (FeaturesDone, VringConfigured)
                | (FeaturesDone, Live)
                | (FeaturesDone, Reset)
                | (MemTableSet, FeaturesDone)
                | (MemTableSet, VringConfigured)
                | (MemTableSet, Live)
                | (MemTableSet, Reset)
                | (VringConfigured, Live)
                | (VringConfigured, Reset)
                | (Live, Live)
                | (Live, Reset)
        )
    }
}

/// Whole backend connection model.
#[derive(Debug, Clone)]
pub struct VhostUserBackend {
    pub state: BackendState,
    /// Negotiated protocol features bitmask.
    pub features: u64,
    /// Memory regions from SET_MEM_TABLE.
    pub mem_table: Vec<MemRegion>,
    /// Configured virtqueues.
    pub vrings: BTreeMap<u16, VirtQueue>,
    /// Backend request fd for async completion (SET_BACKEND_REQ).
    pub backend_req_fd: Option<i32>,
    /// Device state flags (check_device_state).
    pub device_state: u32,
    /// Diagnostics.
    pub notes: Vec<String>,
}

impl Default for VhostUserBackend {
    fn default() -> Self {
        Self {
            state: BackendState::Init,
            features: 0,
            mem_table: Vec::new(),
            vrings: BTreeMap::new(),
            backend_req_fd: None,
            device_state: 0,
            notes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BackendError {
    Truncated(&'static str),
    BadState {
        from: BackendState,
        to: BackendState,
    },
    UnknownMessage(u32),
    QueueOutOfRange(u16),
    MemTableTooLarge(usize),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated(w) => write!(f, "truncated {w}"),
            Self::BadState { from, to } => write!(f, "bad state {from:?} -> {to:?}"),
            Self::UnknownMessage(m) => write!(f, "unknown message {m}"),
            Self::QueueOutOfRange(q) => write!(f, "queue {q} out of range"),
            Self::MemTableTooLarge(n) => write!(f, "mem table has {n} regions"),
        }
    }
}
impl std::error::Error for BackendError {}

/// Max memory regions we'll accept (VHOST_USER_MAX_MEM_SLOTS=64 +1).
pub const MAX_MEM_REGIONS: usize = 65;

/// Max queues.
pub const MAX_QUEUES: u16 = 1024;

impl VhostUserBackend {
    fn transition(&mut self, to: BackendState) -> Result<(), BackendError> {
        if self.state.can_transition_to(to) {
            self.state = to;
            Ok(())
        } else {
            Err(BackendError::BadState {
                from: self.state,
                to,
            })
        }
    }

    /// Handle feature negotiation completion.
    pub fn negotiate_features(&mut self, selected: u64) -> Result<(), BackendError> {
        self.features = selected & self.supported_features();
        self.notes.push(format!("features: 0x{:x}", self.features));
        self.transition(BackendState::FeaturesDone)
    }

    /// Features this backend implementation supports.
    pub fn supported_features(&self) -> u64 {
        feature::VIRTIO_F_VERSION_1
            | feature::VIRTIO_F_NOTIFY_ON_EMPTY
            | feature::VIRTIO_RING_F_EVENT_IDX
            | feature::VIRTIO_RING_F_INDIRECT_DESC
            | feature::VIRTIO_F_ANY_LAYOUT
    }

    /// SET_MEM_TABLE payload: u64 count + count×MemRegion.
    pub fn set_mem_table(&mut self, payload: &[u8]) -> Result<(), BackendError> {
        if payload.len() < 8 {
            return Err(BackendError::Truncated("mem-table-count"));
        }
        let count = u64::from_le_bytes(payload[0..8].try_into().unwrap()) as usize;
        if count > MAX_MEM_REGIONS {
            return Err(BackendError::MemTableTooLarge(count));
        }
        let need = 8 + count * MemRegion::SIZE;
        if payload.len() < need {
            return Err(BackendError::Truncated("mem-table"));
        }
        self.mem_table = (0..count)
            .map(|i| MemRegion::parse(payload, 8 + i * MemRegion::SIZE).unwrap())
            .collect();
        // Move to MemTableSet only from FeaturesDone (or Init for
        // lenient orderings some backends allow).
        if self.state == BackendState::Init || self.state == BackendState::FeaturesDone {
            let _ = self.transition(BackendState::MemTableSet);
        }
        Ok(())
    }

    /// Configure a virtqueue (SET_VRING_NUM + ADDR + BASE sequence).
    pub fn set_vring_num(&mut self, queue: u16, size: u16) -> Result<(), BackendError> {
        if queue >= MAX_QUEUES {
            return Err(BackendError::QueueOutOfRange(queue));
        }
        let q = self.vrings.entry(queue).or_default();
        q.index = queue;
        q.size = size;
        q.mark_ready();
        Ok(())
    }

    pub fn set_vring_addr(
        &mut self,
        queue: u16,
        desc: u64,
        avail: u64,
        used: u64,
    ) -> Result<(), BackendError> {
        let q = self
            .vrings
            .get_mut(&queue)
            .ok_or(BackendError::QueueOutOfRange(queue))?;
        q.desc_addr = desc;
        q.avail_addr = avail;
        q.used_addr = used;
        q.mark_ready();
        Ok(())
    }

    pub fn set_vring_call(&mut self, queue: u16, enabled: bool) -> Result<(), BackendError> {
        let q = self
            .vrings
            .get_mut(&queue)
            .ok_or(BackendError::QueueOutOfRange(queue))?;
        q.call_enabled = enabled;
        Ok(())
    }

    pub fn set_vring_kick(&mut self, queue: u16, enabled: bool) -> Result<(), BackendError> {
        let q = self
            .vrings
            .get_mut(&queue)
            .ok_or(BackendError::QueueOutOfRange(queue))?;
        q.kick_enabled = enabled;
        Ok(())
    }

    /// After all vrings set: advance state.
    pub fn vrings_ready(&mut self) -> Result<(), BackendError> {
        if self.vrings.values().any(|q| q.ready) {
            let _ = self.transition(BackendState::VringConfigured);
            self.transition(BackendState::Live)
        } else {
            Ok(())
        }
    }

    /// RESET_OWNER → back to Init.
    pub fn reset(&mut self) -> Result<(), BackendError> {
        self.transition(BackendState::Reset)?;
        *self = Self::default();
        Ok(())
    }

    /// Translate a guest physical address to a mem-table region.
    pub fn gpa_to_region(&self, gpa: u64) -> Option<usize> {
        self.mem_table
            .iter()
            .position(|r| gpa >= r.guest_addr && gpa < r.guest_addr + r.size)
    }

    /// Dispatch a control message opcode in the current state.
    /// Returns true if handled (request consumed).
    pub fn handle(&mut self, msg: VhostUserMsg, payload: &[u8]) -> Result<bool, BackendError> {
        match msg {
            VhostUserMsg::SetMemTable => {
                self.set_mem_table(payload)?;
                Ok(true)
            }
            VhostUserMsg::SetVringNum => {
                if payload.len() < 6 {
                    return Err(BackendError::Truncated("vring-num"));
                }
                let idx = u16::from_le_bytes([payload[0], payload[1]]);
                let size = u16::from_le_bytes([payload[2], payload[3]]);
                self.set_vring_num(idx, size)?;
                Ok(true)
            }
            VhostUserMsg::SetVringAddr => {
                if payload.len() < 26 {
                    return Err(BackendError::Truncated("vring-addr"));
                }
                let idx = u16::from_le_bytes([payload[0], payload[1]]);
                let g = |o: usize| u64::from_le_bytes(payload[o..o + 8].try_into().unwrap());
                self.set_vring_addr(idx, g(4), g(12), g(20))?;
                Ok(true)
            }
            VhostUserMsg::SetVringCall => {
                if payload.len() < 3 {
                    return Err(BackendError::Truncated("vring-call"));
                }
                let idx = u16::from_le_bytes([payload[0], payload[1]]);
                self.set_vring_call(idx, payload[2] != 0)?;
                Ok(true)
            }
            VhostUserMsg::SetVringKick => {
                if payload.len() < 3 {
                    return Err(BackendError::Truncated("vring-kick"));
                }
                let idx = u16::from_le_bytes([payload[0], payload[1]]);
                self.set_vring_kick(idx, payload[2] != 0)?;
                Ok(true)
            }
            VhostUserMsg::ResetOwner => {
                self.reset()?;
                Ok(true)
            }
            VhostUserMsg::SetBackendReq => {
                if payload.len() >= 4 {
                    self.backend_req_fd =
                        Some(i32::from_le_bytes(payload[0..4].try_into().unwrap()));
                }
                Ok(true)
            }
            VhostUserMsg::GetFeatures | VhostUserMsg::GetProtocolFeatures => Ok(false), // needs reply
            VhostUserMsg::SetFeatures | VhostUserMsg::SetProtocolFeatures => {
                if payload.len() >= 8 {
                    let f = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                    if msg == VhostUserMsg::SetFeatures {
                        let _ = self.negotiate_features(f);
                    } else {
                        self.features = f & self.supported_features();
                        let _ = self.transition(BackendState::FeaturesDone);
                    }
                }
                Ok(true)
            }
            VhostUserMsg::NegotiateFeatures => {
                // VHOST_USER_NEGOTIATE = u64 feature flags
                if payload.len() >= 8 {
                    let want = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                    let _ = self.negotiate_features(want);
                }
                Ok(true)
            }
            VhostUserMsg::Other(_) => Err(BackendError::UnknownMessage(match msg {
                VhostUserMsg::Other(v) => v,
                _ => 0,
            })),
            _ => Ok(false), // recognized but no payload handling here
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_table_payload() -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u64.to_le_bytes()); // 1 region
        let r = MemRegion {
            guest_addr: 0x1000,
            size: 0x10000,
            user_addr: 0x7f000000,
            flags: 0,
        };
        p.extend_from_slice(&r.to_bytes());
        p
    }

    #[test]
    fn mem_region_roundtrip() {
        let r = MemRegion {
            guest_addr: 0x1000,
            size: 0x2000,
            user_addr: 0xdead,
            flags: 1,
        };
        let b = r.to_bytes();
        let p = MemRegion::parse(&b, 0).unwrap();
        assert_eq!(p, r);
    }

    #[test]
    fn backend_lifecycle() {
        let mut b = VhostUserBackend::default();
        assert_eq!(b.state, BackendState::Init);
        // mem table before features — tolerated path via Init
        b.set_mem_table(&mem_table_payload()).unwrap();
        assert_eq!(b.mem_table.len(), 1);
        b.negotiate_features(0xFFFF_FFFF).unwrap();
        assert_ne!(b.state, BackendState::Init);
        // configure queue 0
        b.set_vring_num(0, 128).unwrap();
        b.set_vring_addr(0, 0x2000, 0x3000, 0x4000).unwrap();
        b.set_vring_call(0, true).unwrap();
        b.vrings_ready().unwrap();
        assert_eq!(b.state, BackendState::Live);
        assert!(b.vrings[&0].ready);
        // GPA translation
        assert_eq!(b.gpa_to_region(0x5000), Some(0));
        assert_eq!(b.gpa_to_region(0x1_0000), None);
        b.reset().unwrap();
        assert_eq!(b.state, BackendState::Init);
    }

    #[test]
    fn feature_name_decode() {
        let names = feature_names(feature::VIRTIO_F_VERSION_1 | feature::VIRTIO_RING_F_EVENT_IDX);
        assert!(names.contains(&"version_1"));
        assert!(names.contains(&"event_idx"));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn handle_set_vring_num() {
        let mut b = VhostUserBackend::default();
        let mut p = vec![0u8; 6];
        p[0] = 1;
        p[1] = 0; // queue 1
        p[2] = 0x80;
        p[3] = 0; // size 128
        b.handle(VhostUserMsg::SetVringNum, &p).unwrap();
        assert_eq!(b.vrings[&1].size, 128);
        assert!(b.handle(VhostUserMsg::Other(999), &[]).is_err());
    }

    #[test]
    fn msg_opcode_mapping() {
        assert_eq!(VhostUserMsg::from_u32(5), VhostUserMsg::SetMemTable);
        assert_eq!(VhostUserMsg::from_u32(18), VhostUserMsg::NegotiateFeatures);
        assert!(matches!(
            VhostUserMsg::from_u32(200),
            VhostUserMsg::Other(200)
        ));
    }
}
