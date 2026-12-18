use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::{inl, outl, pause, rdtsc, HZ};
use crate::errno::*;
use crate::fs::{File, Inode, InodeKind};
use crate::mem::mm::{copy_from_user, copy_from_user_value, copy_to_user, copy_to_user_value};
use crate::mem::{phys_to_virt, pmm};
use crate::proc::{jiffies, signal_pending_current, sleep_on, wakeup};
use crate::sync::{alloc_channel, SpinLock};
use crate::sysdefs::*;

const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const AF_INET: u16 = 2;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;
const SOL_SOCKET: i32 = 1;
const SO_ERROR: i32 = 4;
const SO_TYPE: i32 = 3;
const SO_SNDBUF: i32 = 7;
const SO_RCVBUF: i32 = 8;
const SO_PROTOCOL: i32 = 38;
const SO_DOMAIN: i32 = 39;
const MSG_DONTWAIT: i32 = 0x40;
const MSG_PEEK: i32 = 0x2;
const O_RDWR: i32 = 2;

const NET_IP: u32 = 0x0a00_020f;
const NET_NETMASK: u32 = 0xffff_ff00;
const NET_GATEWAY: u32 = 0x0a00_0202;

const ETH_ALEN: usize = 6;
const ETH_HLEN: usize = 14;
const ETH_TYPE_IP: u16 = 0x0800;
const ETH_TYPE_ARP: u16 = 0x0806;
const ETH_MTU: usize = 1500;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

const TCP_CLOSED: i32 = 0;
const TCP_SYN_SENT: i32 = 1;
const TCP_ESTABLISHED: i32 = 2;
const TCP_FIN_WAIT_1: i32 = 3;
const TCP_FIN_WAIT_2: i32 = 4;
const TCP_CLOSE_WAIT: i32 = 5;
const TCP_CLOSING: i32 = 6;
const TCP_LAST_ACK: i32 = 7;
const TCP_TIME_WAIT: i32 = 8;

const SOCK_RECV_CAP: u32 = 131072;
const SOCK_SEND_CAP: u32 = 65536;
const DG_CAP: usize = 16;
const DG_DATA_MAX: usize = 2048;

const E1000_RING: usize = 64;
const E1000_BUF_SIZE: usize = 2048;

const REG_CTRL: u32 = 0x0000;
const REG_EERD: u32 = 0x0014;
const REG_ICR: u32 = 0x00C0;
const REG_IMC: u32 = 0x00D8;
const REG_RCTL: u32 = 0x0100;
const REG_TCTL: u32 = 0x0400;
const REG_TIPG: u32 = 0x0410;
const REG_RDBAL: u32 = 0x2800;
const REG_RDBAH: u32 = 0x2804;
const REG_RDLEN: u32 = 0x2808;
const REG_RDH: u32 = 0x2810;
const REG_RDT: u32 = 0x2818;
const REG_TDBAL: u32 = 0x3800;
const REG_TDBAH: u32 = 0x3804;
const REG_TDLEN: u32 = 0x3808;
const REG_TDH: u32 = 0x3810;
const REG_TDT: u32 = 0x3818;
const REG_RAL: u32 = 0x5400;
const REG_RAH: u32 = 0x5404;
const REG_MTA: u32 = 0x5200;

fn csum_partial(mut sum: u32, data: &[u8]) -> u32 {
    let mut i = 0usize;
    while i + 1 < data.len() {
        sum = sum.wrapping_add(((data[i] as u32) << 8) | data[i + 1] as u32);
        i += 2;
    }
    if i < data.len() {
        sum = sum.wrapping_add((data[i] as u32) << 8);
    }
    sum
}

fn csum_fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn csum_pseudo(saddr: u32, daddr: u32, proto: u8, len: u16) -> u32 {
    let mut sum = 0u32;
    sum = csum_partial(sum, &saddr.to_be_bytes());
    sum = csum_partial(sum, &daddr.to_be_bytes());
    let ph = [0u8, proto, (len >> 8) as u8, (len & 0xff) as u8];
    csum_partial(sum, &ph)
}

// ======================= e1000 =======================

fn mmio_read(mmio: u64, reg: u32) -> u32 {
    unsafe { core::ptr::read_volatile((mmio + reg as u64) as *const u32) }
}

fn mmio_write(mmio: u64, reg: u32, val: u32) {
    unsafe {
        core::ptr::write_volatile((mmio + reg as u64) as *mut u32, val);
        let _ = core::ptr::read_volatile((mmio + reg as u64) as *const u32);
    }
}

fn pci_read32(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (off as u32 & 0xfc);
    outl(0xCF8, addr);
    inl(0xCFC)
}

fn pci_write32(bus: u8, dev: u8, func: u8, off: u8, val: u32) {
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (off as u32 & 0xfc);
    outl(0xCF8, addr);
    outl(0xCFC, val);
}

fn rd_u16(base: u64, off: u64) -> u16 {
    unsafe { core::ptr::read_unaligned((base + off) as *const u16) }
}

fn wr_u16(base: u64, off: u64, v: u16) {
    unsafe { core::ptr::write_unaligned((base + off) as *mut u16, v) }
}

fn rd_u64(base: u64, off: u64) -> u64 {
    unsafe { core::ptr::read_unaligned((base + off) as *const u64) }
}

fn wr_u64(base: u64, off: u64, v: u64) {
    unsafe { core::ptr::write_unaligned((base + off) as *mut u64, v) }
}

fn rd_u8(base: u64, off: u64) -> u8 {
    unsafe { core::ptr::read_volatile((base + off) as *const u8) }
}

fn wr_u8(base: u64, off: u64, v: u8) {
    unsafe { core::ptr::write_volatile((base + off) as *mut u8, v) }
}

struct E1000 {
    mmio: u64,
    mac: [u8; ETH_ALEN],
    rx_ring_pa: u64,
    tx_ring_pa: u64,
    rx_bufs_pa: u64,
    tx_bufs_pa: u64,
    rx_cur: u32,
    tx_cur: u32,
    tx_used: [bool; E1000_RING],
}

impl E1000 {
    fn read(&self, reg: u32) -> u32 {
        mmio_read(self.mmio, reg)
    }
    fn write(&self, reg: u32, val: u32) {
        mmio_write(self.mmio, reg, val);
    }

    fn eeprom_read(&self, addr: u32) -> u16 {
        self.write(REG_EERD, 1u32 | ((addr & 0xff) << 8));
        for _ in 0..100_000 {
            let v = self.read(REG_EERD);
            if v & 2 != 0 {
                return (v >> 16) as u16;
            }
        }
        0xffff
    }

    fn read_mac(&mut self) {
        let w0 = self.eeprom_read(0);
        let w1 = self.eeprom_read(1);
        let w2 = self.eeprom_read(2);
        let mut mac = [
            (w0 & 0xff) as u8,
            (w0 >> 8) as u8,
            (w1 & 0xff) as u8,
            (w1 >> 8) as u8,
            (w2 & 0xff) as u8,
            (w2 >> 8) as u8,
        ];
        let all0 = mac.iter().all(|&b| b == 0);
        let allf = mac.iter().all(|&b| b == 0xff);
        let mut valid = true;
        if all0 || allf {
            let ral = self.read(REG_RAL);
            let rah = self.read(REG_RAH);
            mac = [
                (ral & 0xff) as u8,
                ((ral >> 8) & 0xff) as u8,
                ((ral >> 16) & 0xff) as u8,
                ((ral >> 24) & 0xff) as u8,
                (rah & 0xff) as u8,
                ((rah >> 8) & 0xff) as u8,
            ];
            valid = mac.iter().any(|&b| b != 0);
        }
        if !valid {
            mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        }
        self.mac = mac;
        let ral = mac[0] as u32
            | ((mac[1] as u32) << 8)
            | ((mac[2] as u32) << 16)
            | ((mac[3] as u32) << 24);
        let rah = mac[4] as u32 | ((mac[5] as u32) << 8) | (1u32 << 31);
        self.write(REG_RAL, ral);
        self.write(REG_RAH, rah);
    }

    fn init() -> Option<E1000> {
        let mut found: Option<(u8, u8, u32)> = None;
        for dev in 0u8..32 {
            for func in 0u8..8 {
                let id = pci_read32(0, dev, func, 0);
                let vendor = (id & 0xffff) as u16;
                let device = (id >> 16) as u16;
                if vendor == 0x8086 && device == 0x100e {
                    let bar0 = pci_read32(0, dev, func, 0x10);
                    found = Some((dev, func, bar0));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let (dev, func, raw_bar) = found?;
        let cmd = pci_read32(0, dev, func, 0x04);
        let cmd = (cmd & 0xffff_0000) | ((cmd & 0xffff) | 0x6);
        pci_write32(0, dev, func, 0x04, cmd);
        let bar0 = raw_bar & !0xf;
        if bar0 == 0 {
            return None;
        }
        let mmio = phys_to_virt(bar0 as u64);
        let mut e = E1000 {
            mmio,
            mac: [0; ETH_ALEN],
            rx_ring_pa: 0,
            tx_ring_pa: 0,
            rx_bufs_pa: 0,
            tx_bufs_pa: 0,
            rx_cur: 0,
            tx_cur: 0,
            tx_used: [false; E1000_RING],
        };
        e.write(REG_IMC, 0xffff_ffff);
        let _ = e.read(REG_ICR);
        let ctrl = e.read(REG_CTRL);
        e.write(REG_CTRL, ctrl | (1u32 << 26));
        for _ in 0..100_000 {
            if e.read(REG_CTRL) & (1u32 << 26) == 0 {
                break;
            }
        }
        e.write(REG_IMC, 0xffff_ffff);
        let _ = e.read(REG_ICR);

        let rx_ring_pa = pmm::alloc_page();
        let tx_ring_pa = pmm::alloc_page();
        let rx_bufs_pa = pmm::alloc_pages(32);
        let tx_bufs_pa = pmm::alloc_pages(32);
        if rx_ring_pa == 0 || tx_ring_pa == 0 || rx_bufs_pa == 0 || tx_bufs_pa == 0 {
            return None;
        }
        e.rx_ring_pa = rx_ring_pa;
        e.tx_ring_pa = tx_ring_pa;
        e.rx_bufs_pa = rx_bufs_pa;
        e.tx_bufs_pa = tx_bufs_pa;
        unsafe {
            core::ptr::write_bytes(phys_to_virt(rx_ring_pa) as *mut u8, 0, 4096);
            core::ptr::write_bytes(phys_to_virt(tx_ring_pa) as *mut u8, 0, 4096);
        }
        e.read_mac();
        for i in 0..128u32 {
            e.write(REG_MTA + i * 4, 0);
        }
        let rx_ring = phys_to_virt(rx_ring_pa);
        for i in 0..E1000_RING {
            let base = rx_ring + (i as u64) * 16;
            wr_u64(base, 0, rx_bufs_pa + (i as u64) * (E1000_BUF_SIZE as u64));
            wr_u8(base, 12, 0);
        }
        e.rx_cur = 0;
        e.tx_cur = 0;
        e.write(REG_RDBAL, (rx_ring_pa & 0xffff_ffff) as u32);
        e.write(REG_RDBAH, (rx_ring_pa >> 32) as u32);
        e.write(REG_RDLEN, (E1000_RING * 16) as u32);
        e.write(REG_RDH, 0);
        e.write(REG_RDT, (E1000_RING - 1) as u32);
        e.write(REG_TDBAL, (tx_ring_pa & 0xffff_ffff) as u32);
        e.write(REG_TDBAH, (tx_ring_pa >> 32) as u32);
        e.write(REG_TDLEN, (E1000_RING * 16) as u32);
        e.write(REG_TDH, 0);
        e.write(REG_TDT, 0);
        e.write(REG_TIPG, 0x0060_200A);
        e.write(REG_RCTL, 0x2 | (1 << 15) | (1 << 26));
        e.write(REG_TCTL, 0x2 | 0x8 | (0x10 << 4) | (0x40 << 12));
        let ctrl = e.read(REG_CTRL);
        e.write(REG_CTRL, ctrl | (1 << 6));
        Some(e)
    }

    fn tx_frame(&mut self, frame: &[u8]) -> bool {
        if frame.is_empty() || frame.len() > 1518 {
            return false;
        }
        let idx = self.tx_cur as usize;
        if self.tx_used[idx] {
            let tx_ring = phys_to_virt(self.tx_ring_pa);
            let mut ok = false;
            for _ in 0..200_000 {
                if rd_u8(tx_ring, (idx as u64) * 16 + 12) & 1 != 0 {
                    ok = true;
                    break;
                }
                pause();
            }
            if !ok {
                return false;
            }
        }
        let buf_virt = phys_to_virt(self.tx_bufs_pa + (idx as u64) * E1000_BUF_SIZE as u64);
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), buf_virt as *mut u8, frame.len());
        }
        let desc = phys_to_virt(self.tx_ring_pa) + (idx as u64) * 16;
        wr_u64(desc, 0, self.tx_bufs_pa + (idx as u64) * E1000_BUF_SIZE as u64);
        wr_u16(desc, 8, frame.len() as u16);
        wr_u8(desc, 10, 0);
        wr_u8(desc, 11, 0x0B);
        wr_u8(desc, 12, 0);
        wr_u8(desc, 13, 0);
        wr_u16(desc, 14, 0);
        core::sync::atomic::fence(Ordering::SeqCst);
        self.tx_used[idx] = true;
        self.tx_cur = ((idx + 1) % E1000_RING) as u32;
        self.write(REG_TDT, self.tx_cur);
        true
    }

    fn rx_peek(&self) -> Option<(u64, u16, u8)> {
        let desc = phys_to_virt(self.rx_ring_pa) + (self.rx_cur as u64) * 16;
        let status = rd_u8(desc, 12);
        if status & 1 == 0 {
            return None;
        }
        let addr = rd_u64(desc, 0);
        let len = rd_u16(desc, 8);
        Some((addr, len, status))
    }

    fn rx_complete(&mut self) {
        let desc = phys_to_virt(self.rx_ring_pa) + (self.rx_cur as u64) * 16;
        wr_u8(desc, 12, 0);
        wr_u8(desc, 13, 0);
        wr_u16(desc, 8, 0);
        core::sync::atomic::fence(Ordering::SeqCst);
        self.write(REG_RDT, self.rx_cur);
        self.rx_cur = (self.rx_cur + 1) % E1000_RING as u32;
    }
}

// ======================= network core (ARP/IP) =======================

#[derive(Clone, Copy)]
struct ArpEntry {
    ip: u32,
    mac: [u8; ETH_ALEN],
    valid: bool,
    updated: u64,
}

#[derive(Clone, Copy)]
struct PendingPkt {
    used: bool,
    next_hop: u32,
    len: u16,
    last_req: u64,
    data: [u8; ETH_MTU],
}

const ARP_CACHE: usize = 16;
const ARP_PENDING: usize = 8;

struct NetCore {
    e1000: Option<E1000>,
    arp_cache: [ArpEntry; ARP_CACHE],
    arp_pending: [PendingPkt; ARP_PENDING],
    ip_id_counter: u16,
}

impl NetCore {
    fn eth_send_raw(&mut self, dst_mac: [u8; ETH_ALEN], ethertype: u16, payload: &[u8]) {
        if payload.len() > ETH_MTU {
            return;
        }
        let mac = match &self.e1000 {
            Some(e) => e.mac,
            None => return,
        };
        let mut frame = [0u8; ETH_HLEN + ETH_MTU + 16];
        frame[0..6].copy_from_slice(&dst_mac);
        frame[6..12].copy_from_slice(&mac);
        frame[12..14].copy_from_slice(&ethertype.to_be_bytes());
        frame[14..14 + payload.len()].copy_from_slice(payload);
        let mut total = ETH_HLEN + payload.len();
        if total < 60 {
            frame[total..60].fill(0);
            total = 60;
        }
        if let Some(e) = self.e1000.as_mut() {
            e.tx_frame(&frame[..total]);
        }
    }

    fn arp_find(&self, ip: u32) -> Option<[u8; ETH_ALEN]> {
        for e in self.arp_cache.iter() {
            if e.valid && e.ip == ip {
                return Some(e.mac);
            }
        }
        None
    }

    fn arp_learn(&mut self, ip: u32, mac: [u8; ETH_ALEN]) {
        let mut free_idx: Option<usize> = None;
        for i in 0..ARP_CACHE {
            if self.arp_cache[i].valid && self.arp_cache[i].ip == ip {
                self.arp_cache[i].mac = mac;
                self.arp_cache[i].updated = jiffies();
                return;
            }
            if !self.arp_cache[i].valid && free_idx.is_none() {
                free_idx = Some(i);
            }
        }
        let idx = free_idx.unwrap_or(0);
        self.arp_cache[idx] = ArpEntry {
            ip,
            mac,
            valid: true,
            updated: jiffies(),
        };
    }

    fn arp_send_request(&mut self, ip: u32) {
        let mac = match &self.e1000 {
            Some(e) => e.mac,
            None => return,
        };
        let mut a = [0u8; 28];
        a[0..2].copy_from_slice(&1u16.to_be_bytes());
        a[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
        a[4] = 6;
        a[5] = 4;
        a[6..8].copy_from_slice(&1u16.to_be_bytes());
        a[8..14].copy_from_slice(&mac);
        a[14..18].copy_from_slice(&NET_IP.to_be_bytes());
        a[24..28].copy_from_slice(&ip.to_be_bytes());
        let bcast = [0xffu8; ETH_ALEN];
        self.eth_send_raw(bcast, ETH_TYPE_ARP, &a);
    }

    fn arp_send_reply(&mut self, dst_mac: [u8; ETH_ALEN], dst_ip: u32) {
        let mac = match &self.e1000 {
            Some(e) => e.mac,
            None => return,
        };
        let mut a = [0u8; 28];
        a[0..2].copy_from_slice(&1u16.to_be_bytes());
        a[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
        a[4] = 6;
        a[5] = 4;
        a[6..8].copy_from_slice(&2u16.to_be_bytes());
        a[8..14].copy_from_slice(&mac);
        a[14..18].copy_from_slice(&NET_IP.to_be_bytes());
        a[18..24].copy_from_slice(&dst_mac);
        a[24..28].copy_from_slice(&dst_ip.to_be_bytes());
        self.eth_send_raw(dst_mac, ETH_TYPE_ARP, &a);
    }

    fn arp_flush_pending(&mut self, ip: u32, mac: [u8; ETH_ALEN]) {
        for i in 0..ARP_PENDING {
            if !self.arp_pending[i].used || self.arp_pending[i].next_hop != ip {
                continue;
            }
            let len = self.arp_pending[i].len as usize;
            let mut data = [0u8; ETH_MTU];
            data[..len].copy_from_slice(&self.arp_pending[i].data[..len]);
            self.arp_pending[i].used = false;
            self.eth_send_raw(mac, ETH_TYPE_IP, &data[..len]);
        }
    }

    fn arp_input(&mut self, data: &[u8]) {
        if data.len() < 28 {
            return;
        }
        let htype = u16::from_be_bytes([data[0], data[1]]);
        let ptype = u16::from_be_bytes([data[2], data[3]]);
        if htype != 1 || ptype != 0x0800 || data[4] != 6 || data[5] != 4 {
            return;
        }
        let oper = u16::from_be_bytes([data[6], data[7]]);
        let mut sha = [0u8; 6];
        sha.copy_from_slice(&data[8..14]);
        let spa = u32::from_be_bytes(data[14..18].try_into().unwrap());
        let tpa = u32::from_be_bytes(data[24..28].try_into().unwrap());
        if oper == 1 && tpa == NET_IP {
            self.arp_learn(spa, sha);
            self.arp_send_reply(sha, spa);
            self.arp_flush_pending(spa, sha);
        } else if oper == 2 {
            self.arp_learn(spa, sha);
            self.arp_flush_pending(spa, sha);
        }
    }

    fn eth_send_ip_packet(&mut self, next_hop: u32, ip_pkt: &[u8]) {
        if let Some(mac) = self.arp_find(next_hop) {
            self.eth_send_raw(mac, ETH_TYPE_IP, ip_pkt);
            return;
        }
        let mut slot: Option<usize> = None;
        for i in 0..ARP_PENDING {
            if self.arp_pending[i].used && self.arp_pending[i].next_hop == next_hop {
                slot = Some(i);
                break;
            }
            if !self.arp_pending[i].used && slot.is_none() {
                slot = Some(i);
            }
        }
        let slot = slot.unwrap_or(0);
        if ip_pkt.len() <= ETH_MTU {
            self.arp_pending[slot].used = true;
            self.arp_pending[slot].next_hop = next_hop;
            self.arp_pending[slot].len = ip_pkt.len() as u16;
            self.arp_pending[slot].data[..ip_pkt.len()].copy_from_slice(ip_pkt);
        }
        let now = jiffies();
        let last = self.arp_pending[slot].last_req;
        if last == 0 || now.wrapping_sub(last) > 20 {
            self.arp_pending[slot].last_req = now;
            self.arp_send_request(next_hop);
        }
    }

    fn ip_send(&mut self, dst_ip: u32, proto: u8, payload: &[u8]) -> i32 {
        if self.e1000.is_none() {
            return -ENETUNREACH;
        }
        if payload.len() + 20 > ETH_MTU {
            return -EMSGSIZE;
        }
        let mut pkt = [0u8; ETH_MTU + 16];
        let total = 20 + payload.len();
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        self.ip_id_counter = self.ip_id_counter.wrapping_add(1);
        pkt[4..6].copy_from_slice(&self.ip_id_counter.to_be_bytes());
        pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        pkt[8] = 64;
        pkt[9] = proto;
        pkt[12..16].copy_from_slice(&NET_IP.to_be_bytes());
        pkt[16..20].copy_from_slice(&dst_ip.to_be_bytes());
        let ck = csum_fold(csum_partial(0, &pkt[..20]));
        pkt[10..12].copy_from_slice(&ck.to_be_bytes());
        pkt[20..total].copy_from_slice(payload);
        if dst_ip == NET_IP || (dst_ip & 0xff00_0000) == 0x7f00_0000 {
            return 0;
        }
        let next_hop = if (dst_ip & NET_NETMASK) == (NET_IP & NET_NETMASK) {
            dst_ip
        } else {
            NET_GATEWAY
        };
        self.eth_send_ip_packet(next_hop, &pkt[..total]);
        0
    }

    fn eth_input(&mut self, data: &[u8]) {
        if data.len() < ETH_HLEN {
            return;
        }
        let mac = match &self.e1000 {
            Some(e) => e.mac,
            None => return,
        };
        let mut for_us = true;
        for i in 0..ETH_ALEN {
            if data[i] != mac[i] {
                for_us = false;
                break;
            }
        }
        if !for_us {
            if !data[0..ETH_ALEN].iter().all(|&b| b == 0xff) {
                return;
            }
        }
        let etype = u16::from_be_bytes([data[12], data[13]]);
        let payload = &data[ETH_HLEN..];
        if etype == ETH_TYPE_ARP {
            self.arp_input(payload);
        } else if etype == ETH_TYPE_IP {
            self.ip_input(payload);
        }
    }

    fn ip_input(&mut self, data: &[u8]) {
        if data.len() < 20 {
            return;
        }
        if data[0] >> 4 != 4 {
            return;
        }
        let ihl = ((data[0] & 0x0f) as usize) * 4;
        if ihl < 20 || ihl > data.len() {
            return;
        }
        let tot = u16::from_be_bytes([data[2], data[3]]) as usize;
        if tot < ihl || tot > data.len() {
            return;
        }
        if csum_fold(csum_partial(0, &data[..ihl])) != 0 {
            return;
        }
        let dst = u32::from_be_bytes(data[16..20].try_into().unwrap());
        if dst != NET_IP && dst != 0xffff_ffff {
            return;
        }
        let frag = u16::from_be_bytes([data[6], data[7]]);
        if frag & 0x3fff != 0 {
            return;
        }
        let proto = data[9];
        let src = u32::from_be_bytes(data[12..16].try_into().unwrap());
        let payload = &data[ihl..tot];
        if proto == IPPROTO_UDP {
            self.udp_input(src, payload);
        } else if proto == IPPROTO_TCP {
            self.tcp_input(src, payload);
        }
    }

    fn poll_rx_and_timers(&mut self) {
        loop {
            let hdr = match &self.e1000 {
                Some(e) => e.rx_peek(),
                None => None,
            };
            let (addr, len, status) = match hdr {
                Some(h) => h,
                None => break,
            };
            if status & 2 != 0 && len as usize >= ETH_HLEN && len as usize <= E1000_BUF_SIZE {
                let frame = unsafe {
                    core::slice::from_raw_parts(phys_to_virt(addr) as *const u8, len as usize)
                };
                self.eth_input(frame);
            }
            if let Some(e) = self.e1000.as_mut() {
                e.rx_complete();
            }
        }
        self.net_timers();
    }

    fn net_timers(&mut self) {
        let socks = snapshot_sockets();
        let now = jiffies();
        for sock in socks {
            let mut st = sock.state.lock();
            if st.stype != SOCK_STREAM {
                continue;
            }
            if st.tcp_state == TCP_SYN_SENT {
                if now.wrapping_sub(st.last_tx_tick) >= 50 {
                    st.syn_retries += 1;
                    if st.syn_retries > 20 {
                        st.error = -ETIMEDOUT;
                        st.tcp_state = TCP_CLOSED;
                        sock_bump(&sock);
                        continue;
                    }
                    st.last_tx_tick = now;
                    let iss = st.iss;
                    self.tcp_send_raw(&mut st, iss, TCP_SYN, 0, &[], true);
                }
            } else if st.tcp_state == TCP_ESTABLISHED
                || st.tcp_state == TCP_CLOSE_WAIT
                || st.tcp_state == TCP_FIN_WAIT_1
                || st.tcp_state == TCP_FIN_WAIT_2
                || st.tcp_state == TCP_LAST_ACK
            {
                if now.wrapping_sub(st.last_tx_tick) < 50 {
                    continue;
                }
                if st.send_len > 0 {
                    let mut sent_bytes = if st.snd_nxt > st.snd_una {
                        st.snd_nxt.wrapping_sub(st.snd_una)
                    } else {
                        0
                    };
                    if sent_bytes > st.send_len {
                        sent_bytes = st.send_len;
                    }
                    if sent_bytes > 0 {
                        let mut mss: u32 = if st.peer_mss != 0 {
                            st.peer_mss as u32
                        } else {
                            536
                        };
                        if mss > 1460 {
                            mss = 1460;
                        }
                        let chunk = sent_bytes.min(mss);
                        let mut tmp = [0u8; 1460];
                        let off = ring_index(st.snd_una, st.send_cap);
                        let first = (st.send_cap - off).min(chunk);
                        tmp[..first as usize]
                            .copy_from_slice(&st.send_buf[off as usize..(off + first) as usize]);
                        if first < chunk {
                            tmp[first as usize..chunk as usize]
                                .copy_from_slice(&st.send_buf[..(chunk - first) as usize]);
                        }
                        let rcv_nxt = st.rcv_nxt;
                        let snd_una = st.snd_una;
                        self.tcp_send_raw(
                            &mut st,
                            snd_una,
                            TCP_ACK | TCP_PSH,
                            rcv_nxt,
                            &tmp[..chunk as usize],
                            false,
                        );
                        st.last_tx_tick = now;
                    }
                } else if st.fin_sent && !st.fin_acked {
                    let fin_seq = st.fin_seq;
                    let rcv_nxt = st.rcv_nxt;
                    self.tcp_send_raw(&mut st, fin_seq, TCP_FIN | TCP_ACK, rcv_nxt, &[], false);
                    st.last_tx_tick = now;
                }
            }
        }
    }

    // ======================= TCP =======================

    fn tcp_send_raw(
        &mut self,
        st: &mut SockState,
        seq: u32,
        flags: u8,
        ack: u32,
        payload: &[u8],
        with_mss: bool,
    ) {
        if self.e1000.is_none() {
            return;
        }
        let hlen = 20 + if with_mss { 4 } else { 0 };
        let total = hlen + payload.len();
        if total > 1480 {
            return;
        }
        let mut seg = [0u8; 1600];
        seg[0..2].copy_from_slice(&st.local_port.to_be_bytes());
        seg[2..4].copy_from_slice(&st.remote_port.to_be_bytes());
        seg[4..8].copy_from_slice(&seq.to_be_bytes());
        seg[8..12].copy_from_slice(&ack.to_be_bytes());
        seg[12] = ((hlen / 4) << 4) as u8;
        seg[13] = flags;
        let wnd = tcp_adv_window(st);
        st.last_adv_wnd = wnd as u16;
        seg[14..16].copy_from_slice(&(wnd as u16).to_be_bytes());
        if with_mss {
            seg[20] = 2;
            seg[21] = 4;
            seg[22..24].copy_from_slice(&1460u16.to_be_bytes());
        }
        seg[hlen..hlen + payload.len()].copy_from_slice(payload);
        let sum = csum_pseudo(NET_IP, st.remote_ip, IPPROTO_TCP, total as u16);
        let sum = csum_partial(sum, &seg[..total]);
        seg[16..18].copy_from_slice(&csum_fold(sum).to_be_bytes());
        let rip = st.remote_ip;
        self.ip_send(rip, IPPROTO_TCP, &seg[..total]);
    }

    fn tcp_send_ack(&mut self, st: &mut SockState) {
        if st.tcp_state == TCP_CLOSED {
            return;
        }
        let snd_nxt = st.snd_nxt;
        let rcv_nxt = st.rcv_nxt;
        self.tcp_send_raw(st, snd_nxt, TCP_ACK, rcv_nxt, &[], false);
    }

    fn tcp_output(&mut self, sock: &Arc<Socket>, st: &mut SockState) {
        if st.stype != SOCK_STREAM {
            return;
        }
        if st.tcp_state == TCP_SYN_SENT
            || st.tcp_state == TCP_CLOSED
            || st.tcp_state == TCP_TIME_WAIT
        {
            return;
        }
        loop {
            let data_end = st.snd_una.wrapping_add(st.send_len);
            let unsent = if data_end > st.snd_nxt {
                data_end - st.snd_nxt
            } else {
                0
            };
            if unsent == 0 {
                if st.fin_pending && !st.fin_sent {
                    st.fin_seq = st.snd_nxt;
                    let snd_nxt = st.snd_nxt;
                    let rcv_nxt = st.rcv_nxt;
                    self.tcp_send_raw(st, snd_nxt, TCP_FIN | TCP_ACK, rcv_nxt, &[], false);
                    st.snd_nxt = st.snd_nxt.wrapping_add(1);
                    st.fin_sent = true;
                    st.fin_pending = false;
                    st.last_tx_tick = jiffies();
                    if st.tcp_state == TCP_ESTABLISHED {
                        st.tcp_state = TCP_FIN_WAIT_1;
                    } else if st.tcp_state == TCP_CLOSE_WAIT {
                        st.tcp_state = TCP_LAST_ACK;
                    }
                    sock_bump(sock);
                }
                break;
            }
            let wnd_end = st.snd_una.wrapping_add(st.snd_wnd);
            if st.snd_nxt >= wnd_end {
                break;
            }
            let mut chunk = unsent;
            let avail = wnd_end - st.snd_nxt;
            if chunk > avail {
                chunk = avail;
            }
            let mut mss: u32 = if st.peer_mss != 0 {
                st.peer_mss as u32
            } else {
                536
            };
            if mss > 1460 {
                mss = 1460;
            }
            if chunk > mss {
                chunk = mss;
            }
            if chunk == 0 {
                break;
            }
            let mut tmp = [0u8; 1460];
            let off = ring_index(st.snd_nxt, st.send_cap);
            let first = (st.send_cap - off).min(chunk);
            tmp[..first as usize]
                .copy_from_slice(&st.send_buf[off as usize..(off + first) as usize]);
            if first < chunk {
                tmp[first as usize..chunk as usize]
                    .copy_from_slice(&st.send_buf[..(chunk - first) as usize]);
            }
            let snd_nxt = st.snd_nxt;
            let rcv_nxt = st.rcv_nxt;
            self.tcp_send_raw(
                st,
                snd_nxt,
                TCP_ACK | TCP_PSH,
                rcv_nxt,
                &tmp[..chunk as usize],
                false,
            );
            st.snd_nxt = st.snd_nxt.wrapping_add(chunk);
            st.last_tx_tick = jiffies();
        }
    }

    fn tcp_parse_options(st: &mut SockState, opt: &[u8]) {
        let mut i = 0usize;
        while i < opt.len() {
            let kind = opt[i];
            if kind == 0 {
                break;
            }
            if kind == 1 {
                i += 1;
                continue;
            }
            if i + 1 >= opt.len() {
                break;
            }
            let len = opt[i + 1] as usize;
            if len < 2 || i + len > opt.len() {
                break;
            }
            if kind == 2 && len == 4 {
                let m = u16::from_be_bytes([opt[i + 2], opt[i + 3]]);
                if m >= 64 {
                    st.peer_mss = if m > 1460 { 1460 } else { m };
                }
            }
            i += len;
        }
    }

    fn tcp_on_ack_advance(st: &mut SockState) {
        if st.fin_sent && !st.fin_acked && st.snd_una >= st.fin_seq.wrapping_add(1) {
            st.fin_acked = true;
            if st.tcp_state == TCP_FIN_WAIT_1 {
                st.tcp_state = if st.peer_eof { TCP_TIME_WAIT } else { TCP_FIN_WAIT_2 };
            } else if st.tcp_state == TCP_CLOSING {
                st.tcp_state = TCP_TIME_WAIT;
            } else if st.tcp_state == TCP_LAST_ACK {
                st.tcp_state = TCP_CLOSED;
            }
        }
    }

    fn tcp_input(&mut self, src_ip: u32, data: &[u8]) {
        if data.len() < 20 {
            return;
        }
        let hlen = ((data[12] >> 4) as usize) * 4;
        if hlen < 20 || hlen > data.len() {
            return;
        }
        let sum = csum_pseudo(src_ip, NET_IP, IPPROTO_TCP, data.len() as u16);
        if csum_fold(csum_partial(sum, data)) != 0 {
            return;
        }
        let rport = u16::from_be_bytes([data[0], data[1]]);
        let lport = u16::from_be_bytes([data[2], data[3]]);
        let seq = u32::from_be_bytes(data[4..8].try_into().unwrap());
        let ack = u32::from_be_bytes(data[8..12].try_into().unwrap());
        let flags = data[13];
        let win = u16::from_be_bytes([data[14], data[15]]);
        let payload = &data[hlen..];

        let socks = snapshot_sockets();
        let mut found_idx: Option<usize> = None;
        for (i, s) in socks.iter().enumerate() {
            let st = s.state.lock();
            if st.stype != SOCK_STREAM {
                continue;
            }
            if st.local_port != lport {
                continue;
            }
            if st.remote_port != 0 && (st.remote_port != rport || st.remote_ip != src_ip) {
                continue;
            }
            if st.tcp_state == TCP_CLOSED {
                continue;
            }
            found_idx = Some(i);
            break;
        }
        let sock = match found_idx {
            Some(i) => socks[i].clone(),
            None => return,
        };
        let mut st = sock.state.lock();

        if st.tcp_state == TCP_SYN_SENT {
            if (flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK) && ack == st.snd_nxt {
                st.peer_mss = 536;
                if hlen > 20 {
                    Self::tcp_parse_options(&mut st, &data[20..hlen]);
                }
                st.rcv_nxt = seq.wrapping_add(1);
                st.snd_una = ack;
                st.snd_nxt = ack;
                st.snd_wnd = win as u32;
                st.tcp_state = TCP_ESTABLISHED;
                st.last_tx_tick = jiffies();
                st.syn_retries = 0;
                sock_bump(&sock);
                self.tcp_send_ack(&mut st);
            } else if flags & TCP_RST != 0 {
                st.error = -ECONNREFUSED;
                st.tcp_state = TCP_CLOSED;
                st.peer_eof = true;
                sock_bump(&sock);
            }
            return;
        }
        if st.tcp_state == TCP_CLOSED {
            return;
        }
        if st.tcp_state == TCP_TIME_WAIT {
            if flags & TCP_FIN != 0 {
                self.tcp_send_ack(&mut st);
            }
            return;
        }
        if flags & TCP_RST != 0 {
            st.error = -ECONNRESET;
            st.tcp_state = TCP_CLOSED;
            st.peer_eof = true;
            sock_bump(&sock);
            return;
        }
        if flags & TCP_SYN != 0 {
            self.tcp_send_ack(&mut st);
            return;
        }
        if flags & TCP_ACK != 0 {
            if ack > st.snd_una && ack <= st.snd_nxt {
                let newly = ack.wrapping_sub(st.snd_una);
                let mut data_acked = newly;
                if data_acked > st.send_len {
                    data_acked = st.send_len;
                }
                st.send_len -= data_acked;
                st.snd_una = ack;
                st.snd_wnd = win as u32;
                st.last_tx_tick = jiffies();
                st.syn_retries = 0;
                Self::tcp_on_ack_advance(&mut st);
                sock_bump(&sock);
                self.tcp_output(&sock, &mut st);
            } else if ack == st.snd_una {
                st.snd_wnd = win as u32;
            }
        }

        if !payload.is_empty() {
            let plen = payload.len() as u32;
            if seq == st.rcv_nxt {
                let space = st.recv_cap - st.recv_len;
                let take = plen.min(space);
                if take > 0 {
                    let off = ring_index(st.recv_head.wrapping_add(st.recv_len), st.recv_cap);
                    let first = (st.recv_cap - off).min(take);
                    st.recv_buf[off as usize..(off + first) as usize]
                        .copy_from_slice(&payload[..first as usize]);
                    if first < take {
                        st.recv_buf[..(take - first) as usize]
                            .copy_from_slice(&payload[first as usize..take as usize]);
                    }
                    st.recv_len += take;
                    st.rcv_nxt = st.rcv_nxt.wrapping_add(take);
                    sock_bump(&sock);
                }
                if take < plen {
                    self.tcp_send_ack(&mut st);
                    return;
                }
            } else if seq < st.rcv_nxt {
                let overlap = st.rcv_nxt - seq;
                if overlap < plen {
                    let newlen = plen - overlap;
                    let space = st.recv_cap - st.recv_len;
                    let take = newlen.min(space);
                    if take > 0 {
                        let src = &payload[overlap as usize..];
                        let off =
                            ring_index(st.recv_head.wrapping_add(st.recv_len), st.recv_cap);
                        let first = (st.recv_cap - off).min(take);
                        st.recv_buf[off as usize..(off + first) as usize]
                            .copy_from_slice(&src[..first as usize]);
                        if first < take {
                            st.recv_buf[..(take - first) as usize]
                                .copy_from_slice(&src[first as usize..take as usize]);
                        }
                        st.recv_len += take;
                        st.rcv_nxt = st.rcv_nxt.wrapping_add(take);
                        sock_bump(&sock);
                    }
                }
                self.tcp_send_ack(&mut st);
            } else {
                self.tcp_send_ack(&mut st);
            }
        }

        if flags & TCP_FIN != 0 {
            let plen = payload.len() as u32;
            let fin_seq = seq.wrapping_add(plen);
            if fin_seq == st.rcv_nxt {
                st.rcv_nxt = st.rcv_nxt.wrapping_add(1);
                st.peer_eof = true;
                if st.tcp_state == TCP_ESTABLISHED {
                    st.tcp_state = TCP_CLOSE_WAIT;
                } else if st.tcp_state == TCP_FIN_WAIT_1 {
                    st.tcp_state = if st.fin_acked { TCP_TIME_WAIT } else { TCP_CLOSING };
                } else if st.tcp_state == TCP_FIN_WAIT_2 {
                    st.tcp_state = TCP_TIME_WAIT;
                }
                sock_bump(&sock);
                self.tcp_send_ack(&mut st);
            } else if fin_seq < st.rcv_nxt {
                self.tcp_send_ack(&mut st);
            }
        } else if !payload.is_empty() {
            self.tcp_send_ack(&mut st);
        }
    }

    fn tcp_connect_start(&mut self, st: &mut SockState, rip: u32, rport: u16) {
        if st.local_port == 0 {
            st.local_port = pick_ephemeral_port();
        }
        if st.local_ip == 0 {
            st.local_ip = NET_IP;
        }
        st.remote_ip = rip;
        st.remote_port = rport;
        st.connected = true;
        st.error = 0;
        st.tcp_state = TCP_SYN_SENT;
        st.syn_retries = 0;
        st.iss = (rdtsc() as u32) ^ ((jiffies() as u32).wrapping_mul(2654435761));
        st.snd_una = st.iss;
        st.snd_nxt = st.iss.wrapping_add(1);
        st.snd_wnd = 65535;
        st.rcv_nxt = 0;
        st.peer_mss = 1460;
        st.send_len = 0;
        st.recv_head = 0;
        st.recv_len = 0;
        st.peer_eof = false;
        st.fin_sent = false;
        st.fin_pending = false;
        st.fin_acked = false;
        st.last_tx_tick = jiffies();
        st.connect_deadline = jiffies() + 20 * HZ;
        let iss = st.iss;
        self.tcp_send_raw(st, iss, TCP_SYN, 0, &[], true);
    }

    // ======================= UDP =======================

    fn udp_input(&mut self, src_ip: u32, data: &[u8]) {
        if data.len() < 8 {
            return;
        }
        let sport = u16::from_be_bytes([data[0], data[1]]);
        let dport = u16::from_be_bytes([data[2], data[3]]);
        let ulen = u16::from_be_bytes([data[4], data[5]]) as usize;
        if ulen < 8 || ulen > data.len() {
            return;
        }
        let mut paylen = ulen - 8;
        if paylen > DG_DATA_MAX {
            paylen = DG_DATA_MAX;
        }
        let socks = snapshot_sockets();
        for s in socks {
            let mut st = s.state.lock();
            if st.stype != SOCK_DGRAM {
                continue;
            }
            if st.local_port != dport {
                continue;
            }
            if st.connected && (st.remote_ip != src_ip || st.remote_port != sport) {
                continue;
            }
            if st.dgrams.len() >= DG_CAP {
                continue;
            }
            st.dgrams.push_back(Dgram {
                from_ip: src_ip,
                from_port: sport,
                data: data[8..8 + paylen].to_vec(),
            });
            sock_bump(&s);
            return;
        }
    }

    fn udp_send_packet(
        &mut self,
        st: &mut SockState,
        dst_ip: u32,
        dst_port: u16,
        buf: &[u8],
    ) -> i32 {
        if self.e1000.is_none() {
            return -ENETUNREACH;
        }
        if buf.len() > 1472 {
            return -EMSGSIZE;
        }
        if st.local_port == 0 {
            st.local_port = pick_ephemeral_port();
        }
        if st.local_ip == 0 {
            st.local_ip = NET_IP;
        }
        let mut pkt = [0u8; 1480];
        let total = 8 + buf.len();
        pkt[0..2].copy_from_slice(&st.local_port.to_be_bytes());
        pkt[2..4].copy_from_slice(&dst_port.to_be_bytes());
        pkt[4..6].copy_from_slice(&(total as u16).to_be_bytes());
        pkt[8..total].copy_from_slice(buf);
        let sum = csum_pseudo(NET_IP, dst_ip, IPPROTO_UDP, total as u16);
        let sum = csum_partial(sum, &pkt[..total]);
        let mut ck = csum_fold(sum);
        if ck == 0 {
            ck = 0xffff;
        }
        pkt[6..8].copy_from_slice(&ck.to_be_bytes());
        let r = self.ip_send(dst_ip, IPPROTO_UDP, &pkt[..total]);
        if r < 0 {
            r
        } else {
            buf.len() as i32
        }
    }
}

static NET_CORE: SpinLock<NetCore> = SpinLock::new(NetCore {
    e1000: None,
    arp_cache: [ArpEntry {
        ip: 0,
        mac: [0; ETH_ALEN],
        valid: false,
        updated: 0,
    }; ARP_CACHE],
    arp_pending: [PendingPkt {
        used: false,
        next_hop: 0,
        len: 0,
        last_req: 0,
        data: [0; ETH_MTU],
    }; ARP_PENDING],
    ip_id_counter: 0,
});

// ======================= sockets =======================

struct Dgram {
    from_port: u16,
    from_ip: u32,
    data: Vec<u8>,
}

struct SockState {
    domain: i32,
    stype: i32,
    protocol: i32,
    tcp_state: i32,
    error: i32,
    local_ip: u32,
    local_port: u16,
    remote_ip: u32,
    remote_port: u16,
    connected: bool,
    shut_rd: bool,
    shut_wr: bool,
    peer_eof: bool,
    dgrams: VecDeque<Dgram>,
    recv_buf: Vec<u8>,
    recv_cap: u32,
    recv_head: u32,
    recv_len: u32,
    send_buf: Vec<u8>,
    send_cap: u32,
    send_len: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    rcv_nxt: u32,
    iss: u32,
    peer_mss: u16,
    last_tx_tick: u64,
    fin_seq: u32,
    fin_sent: bool,
    fin_pending: bool,
    fin_acked: bool,
    last_adv_wnd: u16,
    connect_deadline: u64,
    syn_retries: i32,
}

impl SockState {
    fn new(domain: i32, stype: i32, protocol: i32) -> Self {
        let mut s = SockState {
            domain,
            stype,
            protocol,
            tcp_state: TCP_CLOSED,
            error: 0,
            local_ip: NET_IP,
            local_port: 0,
            remote_ip: 0,
            remote_port: 0,
            connected: false,
            shut_rd: false,
            shut_wr: false,
            peer_eof: false,
            dgrams: VecDeque::new(),
            recv_buf: Vec::new(),
            recv_cap: 0,
            recv_head: 0,
            recv_len: 0,
            send_buf: Vec::new(),
            send_cap: 0,
            send_len: 0,
            snd_una: 0,
            snd_nxt: 0,
            snd_wnd: 0,
            rcv_nxt: 0,
            iss: 0,
            peer_mss: 1460,
            last_tx_tick: 0,
            fin_seq: 0,
            fin_sent: false,
            fin_pending: false,
            fin_acked: false,
            last_adv_wnd: 0,
            connect_deadline: 0,
            syn_retries: 0,
        };
        if stype == SOCK_STREAM {
            s.recv_cap = SOCK_RECV_CAP;
            s.send_cap = SOCK_SEND_CAP;
            s.recv_buf = vec![0u8; SOCK_RECV_CAP as usize];
            s.send_buf = vec![0u8; SOCK_SEND_CAP as usize];
        }
        s
    }
}

pub struct Socket {
    state: SpinLock<SockState>,
    read_chan: u64,
    inode: SpinLock<Option<Weak<Inode>>>,
}

static SOCK_LIST: SpinLock<Vec<Weak<Socket>>> = SpinLock::new(Vec::new());
static NEXT_PORT: AtomicU32 = AtomicU32::new(49152);

fn pick_ephemeral_port() -> u16 {
    let v = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
    (49152 + (v % 16384)) as u16
}

fn ring_index(seq: u32, cap: u32) -> u32 {
    seq & (cap - 1)
}

fn tcp_adv_window(st: &SockState) -> u32 {
    let freeb = st.recv_cap - st.recv_len;
    freeb.min(65535)
}

fn snapshot_sockets() -> Vec<Arc<Socket>> {
    let mut list = SOCK_LIST.lock();
    let mut out = Vec::new();
    let mut i = 0;
    while i < list.len() {
        if let Some(s) = list[i].upgrade() {
            out.push(s);
            i += 1;
        } else {
            list.remove(i);
        }
    }
    out
}

fn sock_bump(sock: &Arc<Socket>) {
    let weak = sock.inode.lock().clone();
    if let Some(w) = weak {
        if let Some(ino) = w.upgrade() {
            ino.poll_seq.fetch_add(1, Ordering::Relaxed);
        }
    }
    wakeup(sock.read_chan);
}

fn sock_of(f: &File) -> Option<Arc<Socket>> {
    if let InodeKind::Socket(s) = &f.inode.kind {
        Some(s.clone())
    } else {
        None
    }
}

fn sockaddr_ip(uaddr: u64, alen: i32) -> Result<(u32, u16), i32> {
    if alen < 16 {
        return Err(EINVAL);
    }
    let mut sa = [0u8; 16];
    copy_from_user(uaddr, &mut sa)?;
    let fam = u16::from_ne_bytes([sa[0], sa[1]]);
    if fam != AF_INET {
        return Err(EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([sa[2], sa[3]]);
    let ip = u32::from_be_bytes(sa[4..8].try_into().unwrap());
    Ok((ip, port))
}

fn make_sockaddr(ip: u32, port: u16) -> [u8; 16] {
    let mut sa = [0u8; 16];
    sa[0..2].copy_from_slice(&AF_INET.to_ne_bytes());
    sa[2..4].copy_from_slice(&port.to_be_bytes());
    sa[4..8].copy_from_slice(&ip.to_be_bytes());
    sa
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MsgHdr {
    msg_name: u64,
    msg_namelen: u32,
    pad: u32,
    msg_iov: u64,
    msg_iovlen: u64,
    msg_control: u64,
    msg_controllen: u64,
    msg_flags: i32,
    pad2: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KIovec {
    base: u64,
    len: u64,
}

pub fn net_init() {
    let mut core = NET_CORE.lock();
    for i in 0..ARP_CACHE {
        core.arp_cache[i] = ArpEntry {
            ip: 0,
            mac: [0; ETH_ALEN],
            valid: false,
            updated: 0,
        };
    }
    for i in 0..ARP_PENDING {
        core.arp_pending[i] = PendingPkt {
            used: false,
            next_hop: 0,
            len: 0,
            last_req: 0,
            data: [0; ETH_MTU],
        };
    }
    match E1000::init() {
        Some(e) => {
            let mac = e.mac;
            core.e1000 = Some(e);
            crate::kprintln!(
                "[net] e1000 mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                mac[0],
                mac[1],
                mac[2],
                mac[3],
                mac[4],
                mac[5]
            );
            crate::kprintln!(
                "[net] ip={}.{}.{}.{} gw={}.{}.{}.{}",
                (NET_IP >> 24) & 255,
                (NET_IP >> 16) & 255,
                (NET_IP >> 8) & 255,
                NET_IP & 255,
                (NET_GATEWAY >> 24) & 255,
                (NET_GATEWAY >> 16) & 255,
                (NET_GATEWAY >> 8) & 255,
                NET_GATEWAY & 255
            );
        }
        None => crate::kprintln!("[net] no e1000 NIC found"),
    }
}

pub fn net_poll() {
    let mut core = NET_CORE.lock();
    core.poll_rx_and_timers();
}

pub fn socket_is(f: &File) -> bool {
    matches!(f.inode.kind, InodeKind::Socket(_))
}

pub fn socket_create(
    domain: i32,
    base_type: i32,
    protocol: i32,
    nonblock: bool,
    _cloexec: bool,
) -> Result<Arc<File>, i32> {
    if domain != AF_INET as i32 {
        return Err(EAFNOSUPPORT);
    }
    if base_type != SOCK_STREAM && base_type != SOCK_DGRAM {
        return Err(EPROTONOSUPPORT);
    }
    let mut proto = protocol;
    if proto == 0 {
        proto = if base_type == SOCK_STREAM {
            IPPROTO_TCP as i32
        } else {
            IPPROTO_UDP as i32
        };
    }
    if base_type == SOCK_STREAM && proto != IPPROTO_TCP as i32 {
        return Err(EPROTONOSUPPORT);
    }
    if base_type == SOCK_DGRAM && proto != IPPROTO_UDP as i32 {
        return Err(EPROTONOSUPPORT);
    }
    let st = SockState::new(domain, base_type, proto);
    let sock = Arc::new(Socket {
        state: SpinLock::new(st),
        read_chan: alloc_channel(),
        inode: SpinLock::new(None),
    });
    let ino = Inode::new(
        S_IFSOCK | 0o777,
        InodeKind::Socket(sock.clone()),
        DEVT_SOCKET,
    );
    *sock.inode.lock() = Some(Arc::downgrade(&ino));
    SOCK_LIST.lock().push(Arc::downgrade(&sock));
    let flags = O_RDWR | if nonblock { O_NONBLOCK } else { 0 };
    Ok(File::new(ino, flags))
}

pub fn socket_poll(sock: &Arc<Socket>) -> i16 {
    let st = sock.state.lock();
    let mut ev: i16 = 0;
    if st.stype == SOCK_DGRAM {
        if !st.dgrams.is_empty() && !st.shut_rd {
            ev |= POLLIN | POLLRDNORM;
        }
        ev |= POLLOUT | POLLWRNORM;
        return ev;
    }
    if st.error != 0 {
        return POLLOUT | POLLERR | POLLHUP;
    }
    if st.tcp_state == TCP_SYN_SENT {
        return 0;
    }
    if st.tcp_state == TCP_ESTABLISHED
        || st.tcp_state == TCP_CLOSE_WAIT
        || st.tcp_state == TCP_FIN_WAIT_1
        || st.tcp_state == TCP_FIN_WAIT_2
    {
        if (st.recv_len > 0 || st.peer_eof) && !st.shut_rd {
            ev |= POLLIN | POLLRDNORM;
        }
        if st.send_len < st.send_cap && !st.shut_wr && !st.fin_sent && !st.fin_pending {
            ev |= POLLOUT | POLLWRNORM;
        }
        return ev;
    }
    if st.tcp_state == TCP_CLOSED {
        if st.peer_eof || !st.connected {
            ev |= POLLIN | POLLHUP;
        } else {
            ev |= POLLHUP | POLLERR;
        }
        return ev;
    }
    if st.tcp_state == TCP_TIME_WAIT
        || st.tcp_state == TCP_LAST_ACK
        || st.tcp_state == TCP_CLOSING
    {
        ev |= POLLIN | POLLHUP;
        return ev;
    }
    ev
}

fn tcp_window_should_ack(st: &SockState) -> bool {
    let newadv = tcp_adv_window(st);
    let mss: u32 = if st.peer_mss != 0 {
        st.peer_mss as u32
    } else {
        536
    };
    (newadv > st.last_adv_wnd as u32 + 2 * mss || st.last_adv_wnd < 1460)
        && (st.tcp_state == TCP_ESTABLISHED
            || st.tcp_state == TCP_FIN_WAIT_1
            || st.tcp_state == TCP_FIN_WAIT_2
            || st.tcp_state == TCP_CLOSE_WAIT)
}

enum StreamOp<T> {
    Done(Result<T, i32>),
    Sleep,
}

fn sock_stream_write_kernel(
    sock: &Arc<Socket>,
    data: &[u8],
    nonblock: bool,
) -> Result<usize, i32> {
    {
        let st = sock.state.lock();
        if st.stype != SOCK_STREAM {
            return Err(ENOTSOCK);
        }
    }
    let mut done = 0usize;
    while done < data.len() {
        net_poll();
        let action: StreamOp<usize> = {
            let mut core = NET_CORE.lock();
            let mut st = sock.state.lock();
            if st.shut_wr || st.fin_sent || st.fin_pending {
                StreamOp::Done(Err(EPIPE))
            } else if st.error != 0 {
                let e = st.error;
                StreamOp::Done(Err(-e))
            } else if st.tcp_state == TCP_CLOSED {
                StreamOp::Done(Err(EPIPE))
            } else if st.tcp_state == TCP_SYN_SENT {
                if nonblock {
                    StreamOp::Done(Err(EAGAIN))
                } else if signal_pending_current() {
                    StreamOp::Done(Err(EINTR))
                } else {
                    StreamOp::Sleep
                }
            } else if st.tcp_state == TCP_TIME_WAIT {
                StreamOp::Done(Err(EPIPE))
            } else {
                let space = st.send_cap - st.send_len;
                if space == 0 {
                    if nonblock {
                        StreamOp::Done(Err(EAGAIN))
                    } else if signal_pending_current() {
                        StreamOp::Done(Err(EINTR))
                    } else {
                        StreamOp::Sleep
                    }
                } else {
                    let chunk = (data.len() - done).min(space as usize);
                    let off = ring_index(st.snd_una.wrapping_add(st.send_len), st.send_cap);
                    let first = (st.send_cap - off).min(chunk as u32) as usize;
                    let src = &data[done..done + chunk];
                    st.send_buf[off as usize..off as usize + first].copy_from_slice(&src[..first]);
                    if first < chunk {
                        st.send_buf[..chunk - first].copy_from_slice(&src[first..]);
                    }
                    st.send_len += chunk as u32;
                    core.tcp_output(sock, &mut st);
                    sock_bump(sock);
                    StreamOp::Done(Ok(chunk))
                }
            }
        };
        match action {
            StreamOp::Done(Ok(chunk)) => {
                done += chunk;
                if nonblock {
                    break;
                }
            }
            StreamOp::Done(Err(e)) => {
                return if done > 0 { Ok(done) } else { Err(e) };
            }
            StreamOp::Sleep => {
                let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
            }
        }
    }
    Ok(done)
}

fn sock_stream_read_kernel(
    sock: &Arc<Socket>,
    out: &mut [u8],
    nonblock: bool,
) -> Result<usize, i32> {
    {
        let st = sock.state.lock();
        if st.stype != SOCK_STREAM {
            return Err(ENOTSOCK);
        }
    }
    if out.is_empty() {
        return Ok(0);
    }
    loop {
        net_poll();
        let action: StreamOp<usize> = {
            let mut core = NET_CORE.lock();
            let mut st = sock.state.lock();
            if st.recv_len > 0 {
                let n = (out.len() as u32).min(st.recv_len) as usize;
                let off = ring_index(st.recv_head, st.recv_cap);
                let first = (st.recv_cap - off).min(n as u32) as usize;
                out[..first].copy_from_slice(&st.recv_buf[off as usize..off as usize + first]);
                if first < n {
                    out[first..n].copy_from_slice(&st.recv_buf[..n - first]);
                }
                st.recv_head = (st.recv_head + n as u32) & (st.recv_cap - 1);
                st.recv_len -= n as u32;
                if tcp_window_should_ack(&st) {
                    core.tcp_send_ack(&mut st);
                }
                StreamOp::Done(Ok(n))
            } else if st.error != 0 {
                let e = st.error;
                st.error = 0;
                StreamOp::Done(Err(-e))
            } else if st.peer_eof
                || st.tcp_state == TCP_CLOSE_WAIT
                || st.tcp_state == TCP_TIME_WAIT
                || st.tcp_state == TCP_LAST_ACK
                || st.tcp_state == TCP_CLOSED
            {
                if st.tcp_state == TCP_CLOSED && !st.peer_eof && st.connected {
                    StreamOp::Done(Err(ECONNRESET))
                } else {
                    StreamOp::Done(Ok(0))
                }
            } else if st.tcp_state == TCP_SYN_SENT {
                if nonblock {
                    StreamOp::Done(Err(EAGAIN))
                } else if signal_pending_current() {
                    StreamOp::Done(Err(EINTR))
                } else {
                    StreamOp::Sleep
                }
            } else if nonblock {
                StreamOp::Done(Err(EAGAIN))
            } else if signal_pending_current() {
                StreamOp::Done(Err(EINTR))
            } else {
                StreamOp::Sleep
            }
        };
        match action {
            StreamOp::Done(r) => return r,
            StreamOp::Sleep => {
                let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
            }
        }
    }
}

pub fn socket_read(
    sock: &Arc<Socket>,
    out: &mut [u8],
    nonblock: bool,
) -> Result<usize, i32> {
    let stype = sock.state.lock().stype;
    if stype == SOCK_DGRAM {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            net_poll();
            let popped = {
                let mut st = sock.state.lock();
                st.dgrams.pop_front()
            };
            if let Some(dg) = popped {
                let n = out.len().min(dg.data.len());
                out[..n].copy_from_slice(&dg.data[..n]);
                sock_bump(sock);
                return Ok(n);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if signal_pending_current() {
                return Err(EINTR);
            }
            let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
        }
    }
    sock_stream_read_kernel(sock, out, nonblock)
}

pub fn socket_write(
    sock: &Arc<Socket>,
    data: &[u8],
    nonblock: bool,
) -> Result<usize, i32> {
    let (stype, connected, rip, rport) = {
        let st = sock.state.lock();
        (st.stype, st.connected, st.remote_ip, st.remote_port)
    };
    if stype == SOCK_DGRAM {
        if !connected {
            return Err(EDESTADDRREQ);
        }
        net_poll();
        let mut core = NET_CORE.lock();
        let mut st = sock.state.lock();
        let r = core.udp_send_packet(&mut st, rip, rport, data);
        if r < 0 {
            Err(-r)
        } else {
            Ok(r as usize)
        }
    } else {
        sock_stream_write_kernel(sock, data, nonblock)
    }
}

pub fn socket_connect_user(f: &File, uaddr: u64, alen: i32) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    let stype = sock.state.lock().stype;
    if stype == SOCK_DGRAM {
        if alen <= 0 {
            let mut st = sock.state.lock();
            st.remote_ip = 0;
            st.remote_port = 0;
            st.connected = false;
            return 0;
        }
        let (ip, port) = match sockaddr_ip(uaddr, alen) {
            Ok(v) => v,
            Err(e) => return -e,
        };
        {
            let mut st = sock.state.lock();
            st.remote_ip = ip;
            st.remote_port = port;
            st.connected = true;
            if st.local_port == 0 {
                st.local_port = pick_ephemeral_port();
            }
        }
        return 0;
    }
    {
        let st = sock.state.lock();
        if st.tcp_state != TCP_CLOSED {
            if st.tcp_state == TCP_SYN_SENT {
                return -EALREADY;
            }
            return -EISCONN;
        }
    }
    let (ip, port) = match sockaddr_ip(uaddr, alen) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    {
        let mut core = NET_CORE.lock();
        let mut st = sock.state.lock();
        core.tcp_connect_start(&mut st, ip, port);
        sock_bump(&sock);
    }
    if f.get_flags() & O_NONBLOCK != 0 {
        return -EINPROGRESS;
    }
    loop {
        net_poll();
        let state = {
            let mut st = sock.state.lock();
            if st.tcp_state == TCP_SYN_SENT && jiffies() >= st.connect_deadline {
                st.error = -ETIMEDOUT;
                st.tcp_state = TCP_CLOSED;
                sock_bump(&sock);
            }
            st.tcp_state
        };
        if state != TCP_SYN_SENT {
            break;
        }
        if signal_pending_current() {
            return -EINTR;
        }
        let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
    }
    let mut st = sock.state.lock();
    if st.tcp_state == TCP_ESTABLISHED {
        0
    } else {
        let e = if st.error != 0 { st.error } else { -ECONNREFUSED };
        st.error = 0;
        e
    }
}

pub fn socket_bind_user(f: &File, uaddr: u64, alen: i32) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    let (ip, mut port) = match sockaddr_ip(uaddr, alen) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    if port == 0 {
        port = pick_ephemeral_port();
    }
    let mut st = sock.state.lock();
    st.local_port = port;
    if ip != 0 {
        st.local_ip = ip;
    }
    0
}

pub fn socket_listen_file(f: &File, _backlog: i32) -> i32 {
    match sock_of(f) {
        Some(_) => -EOPNOTSUPP,
        None => -ENOTSOCK,
    }
}

pub fn socket_accept_user(f: &File, _addr: u64, _ulen: u64, _flags: i32) -> i32 {
    match sock_of(f) {
        Some(_) => -EOPNOTSUPP,
        None => -ENOTSOCK,
    }
}

pub fn socket_getname_user(f: &File, uaddr: u64, ulenptr: u64, peer: i32) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    let mut ulen = 0i32;
    if copy_from_user_value(ulenptr, &mut ulen).is_err() {
        return -EFAULT;
    }
    if ulen < 0 {
        return -EINVAL;
    }
    let sa = {
        let st = sock.state.lock();
        if peer != 0 && !st.connected {
            return -ENOTCONN;
        }
        make_sockaddr(
            if peer != 0 { st.remote_ip } else { st.local_ip },
            if peer != 0 { st.remote_port } else { st.local_port },
        )
    };
    let cp = ulen.min(16) as usize;
    if cp > 0 && copy_to_user(uaddr, &sa[..cp]).is_err() {
        return -EFAULT;
    }
    let actual = 16i32;
    if copy_to_user_value(ulenptr, &actual).is_err() {
        return -EFAULT;
    }
    0
}

pub fn socket_setsockopt_file(f: &File, level: i32, _opt: i32, _val: u64, _len: i32) -> i32 {
    if sock_of(f).is_none() {
        return -ENOTSOCK;
    }
    if level == SOL_SOCKET || level == 0 || level == 6 || level == 41 {
        return 0;
    }
    -ENOPROTOOPT
}

pub fn socket_getsockopt_file(f: &File, level: i32, opt: i32, uval: u64, ulenptr: u64) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    let mut ulen = 0i32;
    if copy_from_user_value(ulenptr, &mut ulen).is_err() {
        return -EFAULT;
    }
    if ulen < 0 {
        return -EINVAL;
    }
    let value: i32 = if level == SOL_SOCKET {
        let st = sock.state.lock();
        match opt {
            SO_TYPE => st.stype,
            SO_DOMAIN => st.domain,
            SO_PROTOCOL => st.protocol,
            SO_ERROR => -st.error,
            SO_SNDBUF | SO_RCVBUF => 65536,
            _ => 0,
        }
    } else {
        0
    };
    let n = ulen.min(4) as usize;
    if n > 0 && copy_to_user(uval, &value.to_ne_bytes()[..n]).is_err() {
        return -EFAULT;
    }
    let actual = n as i32;
    if copy_to_user_value(ulenptr, &actual).is_err() {
        return -EFAULT;
    }
    0
}

pub fn socket_shutdown_file(f: &File, how: i32) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    {
        let mut core = NET_CORE.lock();
        let mut st = sock.state.lock();
        if st.stype == SOCK_DGRAM {
            return 0;
        }
        if how == 1 || how == 2 {
            st.shut_wr = true;
            if !st.fin_sent
                && !st.fin_pending
                && st.tcp_state != TCP_CLOSED
                && st.tcp_state != TCP_SYN_SENT
            {
                st.fin_pending = true;
                core.tcp_output(&sock, &mut st);
            }
        }
        if how == 0 || how == 2 {
            st.shut_rd = true;
        }
    }
    0
}

fn send_common(
    f: &File,
    sock: &Arc<Socket>,
    ubuf: u64,
    len: usize,
    flags: i32,
    dst_ip: u32,
    dst_port: u16,
    has_dst: bool,
) -> i64 {
    let nonblock = (f.get_flags() & O_NONBLOCK != 0) || (flags & MSG_DONTWAIT != 0);
    let stype = sock.state.lock().stype;
    if stype == SOCK_DGRAM {
        let (connected, rip, rport) = {
            let st = sock.state.lock();
            (st.connected, st.remote_ip, st.remote_port)
        };
        let (ip, port) = if has_dst {
            (dst_ip, dst_port)
        } else {
            if !connected {
                return -EDESTADDRREQ as i64;
            }
            (rip, rport)
        };
        if len > 1472 {
            return -EMSGSIZE as i64;
        }
        let mut tmp = [0u8; 1472];
        if len > 0 && copy_from_user(ubuf, &mut tmp[..len]).is_err() {
            return -EFAULT as i64;
        }
        net_poll();
        let mut core = NET_CORE.lock();
        let mut st = sock.state.lock();
        core.udp_send_packet(&mut st, ip, port, &tmp[..len]) as i64
    } else {
        let mut done = 0usize;
        let mut tmp = [0u8; 4096];
        while done < len {
            let chunk = (len - done).min(4096);
            if copy_from_user(ubuf + done as u64, &mut tmp[..chunk]).is_err() {
                return if done > 0 { done as i64 } else { -EFAULT as i64 };
            }
            match sock_stream_write_kernel(sock, &tmp[..chunk], nonblock) {
                Ok(r) => {
                    done += r;
                    if r < chunk {
                        break;
                    }
                }
                Err(e) => {
                    return if done > 0 {
                        done as i64
                    } else {
                        -(e as i64)
                    };
                }
            }
        }
        done as i64
    }
}

fn recv_common(
    f: &File,
    sock: &Arc<Socket>,
    ubuf: u64,
    len: usize,
    flags: i32,
    uaddr: u64,
    ualenptr: u64,
    want_addr: bool,
) -> i64 {
    let nonblock = (f.get_flags() & O_NONBLOCK != 0) || (flags & MSG_DONTWAIT != 0);
    let peek = flags & MSG_PEEK != 0;
    if len == 0 {
        return 0;
    }
    let stype = sock.state.lock().stype;
    if stype == SOCK_DGRAM {
        loop {
            net_poll();
            let item = {
                let st = sock.state.lock();
                if st.shut_rd {
                    return 0;
                }
                st.dgrams
                    .front()
                    .map(|dg| (dg.from_ip, dg.from_port, dg.data.clone()))
            };
            if let Some((from_ip, from_port, data)) = item {
                let n = len.min(data.len());
                if n > 0 && copy_to_user(ubuf, &data[..n]).is_err() {
                    return -EFAULT as i64;
                }
                if !peek {
                    {
                        let mut st = sock.state.lock();
                        st.dgrams.pop_front();
                    }
                    sock_bump(sock);
                }
                if want_addr && uaddr != 0 && ualenptr != 0 {
                    let mut ulen = 0i32;
                    let _ = copy_from_user_value(ualenptr, &mut ulen);
                    let sa = make_sockaddr(from_ip, from_port);
                    let cp = if ulen < 16 { ulen.max(0) as usize } else { 16 };
                    if cp > 0 {
                        let _ = copy_to_user(uaddr, &sa[..cp]);
                    }
                    let actual = 16i32;
                    let _ = copy_to_user_value(ualenptr, &actual);
                }
                return n as i64;
            }
            if nonblock {
                return -EAGAIN as i64;
            }
            if signal_pending_current() {
                return -EINTR as i64;
            }
            let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
        }
    }
    if want_addr && uaddr != 0 && ualenptr != 0 {
        let actual = 0i32;
        let _ = copy_to_user_value(ualenptr, &actual);
    }
    loop {
        net_poll();
        enum Op {
            Done(i64),
            Sleep,
        }
        let op = {
            let mut core = NET_CORE.lock();
            let mut st = sock.state.lock();
            if st.recv_len > 0 {
                let n = len.min(st.recv_len as usize);
                let mut done = 0usize;
                let mut tmp = [0u8; 4096];
                while done < n {
                    let chunk = (n - done).min(4096);
                    let o = ring_index(st.recv_head.wrapping_add(done as u32), st.recv_cap);
                    let fst = (st.recv_cap - o).min(chunk as u32) as usize;
                    tmp[..fst].copy_from_slice(&st.recv_buf[o as usize..o as usize + fst]);
                    if fst < chunk {
                        tmp[fst..chunk].copy_from_slice(&st.recv_buf[..chunk - fst]);
                    }
                    if copy_to_user(ubuf + done as u64, &tmp[..chunk]).is_err() {
                        return -EFAULT as i64;
                    }
                    done += chunk;
                }
                if !peek {
                    st.recv_head = (st.recv_head.wrapping_add(n as u32)) & (st.recv_cap - 1);
                    st.recv_len -= n as u32;
                    if tcp_window_should_ack(&st) {
                        core.tcp_send_ack(&mut st);
                    }
                }
                Op::Done(n as i64)
            } else if st.error != 0 {
                let e = st.error;
                st.error = 0;
                Op::Done(e as i64)
            } else if st.peer_eof
                || st.tcp_state == TCP_CLOSE_WAIT
                || st.tcp_state == TCP_TIME_WAIT
                || st.tcp_state == TCP_LAST_ACK
                || st.tcp_state == TCP_CLOSED
            {
                if st.tcp_state == TCP_CLOSED && !st.peer_eof && st.connected {
                    Op::Done(-ECONNRESET as i64)
                } else {
                    Op::Done(0)
                }
            } else if st.tcp_state == TCP_SYN_SENT
                || st.tcp_state == TCP_ESTABLISHED
                || st.tcp_state == TCP_FIN_WAIT_1
                || st.tcp_state == TCP_FIN_WAIT_2
            {
                if nonblock {
                    Op::Done(-EAGAIN as i64)
                } else if signal_pending_current() {
                    Op::Done(-EINTR as i64)
                } else {
                    Op::Sleep
                }
            } else if nonblock {
                Op::Done(-EAGAIN as i64)
            } else if signal_pending_current() {
                Op::Done(-EINTR as i64)
            } else {
                Op::Sleep
            }
        };
        match op {
            Op::Done(v) => return v,
            Op::Sleep => {
                let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
            }
        }
    }
}

pub fn socket_sendto_user(
    f: &File,
    ubuf: u64,
    len: usize,
    flags: i32,
    uaddr: u64,
    alen: i32,
) -> i64 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK as i64,
    };
    let mut ip = 0u32;
    let mut port = 0u16;
    let mut has_dst = false;
    if uaddr != 0 && alen > 0 {
        match sockaddr_ip(uaddr, alen) {
            Ok((a, p)) => {
                ip = a;
                port = p;
                has_dst = true;
            }
            Err(e) => return -(e as i64),
        }
    }
    send_common(f, &sock, ubuf, len, flags, ip, port, has_dst)
}

pub fn socket_recvfrom_user(
    f: &File,
    ubuf: u64,
    len: usize,
    flags: i32,
    uaddr: u64,
    ualenptr: u64,
) -> i64 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK as i64,
    };
    recv_common(f, &sock, ubuf, len, flags, uaddr, ualenptr, uaddr != 0)
}

pub fn socket_sendmsg_user(f: &File, umsg: u64, flags: i32) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    let mut mh = MsgHdr::default();
    if copy_from_user_value(umsg, &mut mh).is_err() {
        return -EFAULT;
    }
    let mut ip = 0u32;
    let mut port = 0u16;
    let mut has_dst = false;
    if mh.msg_name != 0 && mh.msg_namelen > 0 {
        match sockaddr_ip(mh.msg_name, mh.msg_namelen as i32) {
            Ok((a, p)) => {
                ip = a;
                port = p;
                has_dst = true;
            }
            Err(e) => return -e,
        }
    }
    if mh.msg_iovlen > 64 {
        return -EINVAL;
    }
    let stype = sock.state.lock().stype;
    if stype == SOCK_DGRAM {
        let mut tmp = [0u8; 1472];
        let mut total = 0usize;
        for i in 0..mh.msg_iovlen {
            let mut iov = KIovec::default();
            if copy_from_user_value(mh.msg_iov + i * 16, &mut iov).is_err() {
                return -EFAULT;
            }
            if iov.len > (1472 - total) as u64 {
                return -EMSGSIZE;
            }
            if iov.len > 0
                && copy_from_user(iov.base, &mut tmp[total..total + iov.len as usize]).is_err()
            {
                return -EFAULT;
            }
            total += iov.len as usize;
        }
        let (connected, rip, rport) = {
            let st = sock.state.lock();
            (st.connected, st.remote_ip, st.remote_port)
        };
        if !has_dst {
            if !connected {
                return -EDESTADDRREQ;
            }
            ip = rip;
            port = rport;
        }
        net_poll();
        let mut core = NET_CORE.lock();
        let mut st = sock.state.lock();
        return core.udp_send_packet(&mut st, ip, port, &tmp[..total]);
    }
    let mut total = 0i32;
    for i in 0..mh.msg_iovlen {
        let mut iov = KIovec::default();
        if copy_from_user_value(mh.msg_iov + i * 16, &mut iov).is_err() {
            return if total != 0 { total } else { -EFAULT };
        }
        let r = send_common(f, &sock, iov.base, iov.len as usize, flags, ip, port, has_dst);
        if r < 0 {
            return if total != 0 { total } else { r as i32 };
        }
        total += r as i32;
        if (r as u64) < iov.len {
            break;
        }
    }
    total
}

pub fn socket_recvmsg_user(f: &File, umsg: u64, flags: i32) -> i32 {
    let sock = match sock_of(f) {
        Some(s) => s,
        None => return -ENOTSOCK,
    };
    let mut mh = MsgHdr::default();
    if copy_from_user_value(umsg, &mut mh).is_err() {
        return -EFAULT;
    }
    if mh.msg_iovlen > 64 {
        return -EINVAL;
    }
    let nonblock = (f.get_flags() & O_NONBLOCK != 0) || (flags & MSG_DONTWAIT != 0);
    let peek = flags & MSG_PEEK != 0;
    let stype = sock.state.lock().stype;
    if stype == SOCK_DGRAM {
        loop {
            net_poll();
            let item = sock
                .state
                .lock()
                .dgrams
                .front()
                .map(|dg| (dg.from_ip, dg.from_port, dg.data.clone()));
            if let Some((from_ip, from_port, data)) = item {
                let dglen = data.len();
                let mut copied = 0usize;
                for i in 0..mh.msg_iovlen {
                    if copied >= dglen {
                        break;
                    }
                    let mut iov = KIovec::default();
                    if copy_from_user_value(mh.msg_iov + i * 16, &mut iov).is_err() {
                        return -EFAULT;
                    }
                    if iov.len == 0 {
                        continue;
                    }
                    let chunk = (dglen - copied).min(iov.len as usize);
                    if copy_to_user(iov.base, &data[copied..copied + chunk]).is_err() {
                        return -EFAULT;
                    }
                    copied += chunk;
                }
                if mh.msg_name != 0 && mh.msg_namelen > 0 {
                    let sa = make_sockaddr(from_ip, from_port);
                    let cp = mh.msg_namelen.min(16) as usize;
                    if copy_to_user(mh.msg_name, &sa[..cp]).is_err() {
                        return -EFAULT;
                    }
                    mh.msg_namelen = 16;
                }
                mh.msg_flags = 0;
                if !peek {
                    {
                        let mut st = sock.state.lock();
                        st.dgrams.pop_front();
                    }
                    sock_bump(&sock);
                }
                if copy_to_user_value(umsg, &mh).is_err() {
                    return -EFAULT;
                }
                return copied as i32;
            }
            if nonblock {
                return -EAGAIN;
            }
            if signal_pending_current() {
                return -EINTR;
            }
            let _ = sleep_on(sock.read_chan, jiffies() + 1, true);
        }
    }
    let mut total = 0i32;
    for i in 0..mh.msg_iovlen {
        let mut iov = KIovec::default();
        if copy_from_user_value(mh.msg_iov + i * 16, &mut iov).is_err() {
            return if total != 0 { total } else { -EFAULT };
        }
        if iov.len == 0 {
            continue;
        }
        let r = recv_common(f, &sock, iov.base, iov.len as usize, flags, 0, 0, false);
        if r < 0 {
            return if total != 0 { total } else { r as i32 };
        }
        total += r as i32;
        if (r as u64) < iov.len || r == 0 {
            break;
        }
    }
    mh.msg_flags = 0;
    if mh.msg_name != 0 {
        mh.msg_namelen = 0;
    }
    if copy_to_user_value(umsg, &mh).is_err() {
        return -EFAULT;
    }
    total
}
