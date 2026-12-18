#include "fs.h"
#include "sched.h"
#include "signal.h"
#include "mm.h"
#include "string.h"
#include "errno.h"
#include "fcntl.h"
#include "x86.h"
#include "printk.h"

/* ---------------- byte order / checksum helpers ---------------- */
static inline u16 htons16(u16 v) { return (u16)((v >> 8) | (v << 8)); }
static inline u16 ntohs16(u16 v) { return htons16(v); }
static inline u32 bswap32(u32 v)
{
    return ((v & 0xffu) << 24) | ((v & 0xff00u) << 8) |
           ((v >> 8) & 0xff00u) | ((v >> 24) & 0xffu);
}
static inline u32 htonl32(u32 v) { return bswap32(v); }
static inline u32 ntohl32(u32 v) { return bswap32(v); }

#define IP4(a, b, c, d) (((u32)(a) << 24) | ((u32)(b) << 16) | ((u32)(c) << 8) | (u32)(d))

#define NET_IP       IP4(10, 0, 2, 15)
#define NET_NETMASK  IP4(255, 255, 255, 0)
#define NET_GATEWAY  IP4(10, 0, 2, 2)
#define NET_DNS      IP4(10, 0, 2, 3)

#define ETH_ALEN 6
#define ETH_HLEN 14
#define ETH_TYPE_IP  0x0800
#define ETH_TYPE_ARP 0x0806
#define ETH_MTU 1500

#define IPPROTO_ICMP 1
#define IPPROTO_TCP  6
#define IPPROTO_UDP  17

struct eth_hdr {
    u8 dst[ETH_ALEN];
    u8 src[ETH_ALEN];
    u16 type;
} PACKED;

struct arp_hdr {
    u16 htype, ptype;
    u8 hlen, plen;
    u16 oper;
    u8 sha[ETH_ALEN];
    u32 spa;
    u8 tha[ETH_ALEN];
    u32 tpa;
} PACKED;

struct ip_hdr {
    u8 ver_ihl;
    u8 tos;
    u16 tot_len;
    u16 id;
    u16 frag_off;
    u8 ttl;
    u8 proto;
    u16 check;
    u32 saddr;
    u32 daddr;
} PACKED;

struct udp_hdr {
    u16 sport, dport;
    u16 len, check;
} PACKED;

struct tcp_hdr {
    u16 sport, dport;
    u32 seq, ack;
    u8 off;
    u8 flags;
    u16 window, check, urg;
} PACKED;

#define TCP_FIN 0x01
#define TCP_SYN 0x02
#define TCP_RST 0x04
#define TCP_PSH 0x08
#define TCP_ACK 0x10
#define TCP_URG 0x20

static u32 csum_partial(u32 sum, const void *data, size_t len)
{
    const u8 *p = data;
    while (len > 1) {
        sum += ((u32)p[0] << 8) | p[1];
        p += 2;
        len -= 2;
    }
    if (len) sum += (u32)p[0] << 8;
    return sum;
}

static u16 csum_fold(u32 sum)
{
    while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
    return (u16)~sum;
}

static u32 csum_pseudo(u32 sum, u32 saddr_net, u32 daddr_net, u8 proto, u16 len)
{
    sum = csum_partial(sum, &saddr_net, 4);
    sum = csum_partial(sum, &daddr_net, 4);
    u8 ph[4];
    ph[0] = 0;
    ph[1] = proto;
    ph[2] = (u8)(len >> 8);
    ph[3] = (u8)len;
    return csum_partial(sum, ph, 4);
}

/* ---------------- e1000 NIC driver ---------------- */
#define E1000_REG_CTRL   0x0000
#define E1000_REG_STATUS 0x0008
#define E1000_REG_EERD   0x0014
#define E1000_REG_ICR    0x00C0
#define E1000_REG_IMS    0x00D0
#define E1000_REG_IMC    0x00D8
#define E1000_REG_RCTL   0x0100
#define E1000_REG_TCTL   0x0400
#define E1000_REG_TIPG   0x0410
#define E1000_REG_RDBAL  0x2800
#define E1000_REG_RDBAH  0x2804
#define E1000_REG_RDLEN  0x2808
#define E1000_REG_RDH    0x2810
#define E1000_REG_RDT    0x2818
#define E1000_REG_TDBAL  0x3800
#define E1000_REG_TDBAH  0x3804
#define E1000_REG_TDLEN  0x3808
#define E1000_REG_TDH    0x3810
#define E1000_REG_TDT    0x3818
#define E1000_REG_RAL    0x5400
#define E1000_REG_RAH    0x5404
#define E1000_REG_MTA    0x5200

#define E1000_RING 64
#define E1000_BUF_SIZE 2048

struct e1000_rx_desc {
    u64 addr;
    u16 length;
    u16 checksum;
    u8 status;
    u8 errors;
    u16 special;
} PACKED;

struct e1000_tx_desc {
    u64 addr;
    u16 length;
    u8 cso;
    u8 cmd;
    u8 status;
    u8 css;
    u16 special;
} PACKED;

static volatile u32 *e1000_mmio;
static int e1000_present;
static u8 net_mac[ETH_ALEN];
static struct e1000_rx_desc *e1000_rx_ring;
static struct e1000_tx_desc *e1000_tx_ring;
static u64 e1000_rx_ring_pa;
static u64 e1000_tx_ring_pa;
static u8 *e1000_rx_bufs;
static u64 e1000_rx_bufs_pa;
static u8 *e1000_tx_bufs;
static u64 e1000_tx_bufs_pa;
static u32 e1000_rx_cur;
static u32 e1000_tx_cur;
static u8 e1000_tx_used[E1000_RING];

static inline u32 e1000_read(u32 reg)
{
    return *(volatile u32 *)((u64)e1000_mmio + reg);
}

static inline void e1000_write(u32 reg, u32 val)
{
    *(volatile u32 *)((u64)e1000_mmio + reg) = val;
    (void)*(volatile u32 *)((u64)e1000_mmio + reg);
}

static u32 pci_read32(u8 bus, u8 dev, u8 fn, u8 off)
{
    u32 addr = 0x80000000u | ((u32)bus << 16) | ((u32)dev << 11) |
               ((u32)fn << 8) | (off & 0xfc);
    outl(0xCF8, addr);
    return inl(0xCFC);
}

static void pci_write32(u8 bus, u8 dev, u8 fn, u8 off, u32 val)
{
    u32 addr = 0x80000000u | ((u32)bus << 16) | ((u32)dev << 11) |
               ((u32)fn << 8) | (off & 0xfc);
    outl(0xCF8, addr);
    outl(0xCFC, val);
}

static u16 e1000_eeprom_read(u32 addr)
{
    e1000_write(E1000_REG_EERD, 1u | ((addr & 0xff) << 8));
    for (int i = 0; i < 100000; i++) {
        u32 v = e1000_read(E1000_REG_EERD);
        if (v & 2u) return (u16)(v >> 16);
    }
    return 0xffff;
}

static void e1000_read_mac(void)
{
    u16 w0 = e1000_eeprom_read(0);
    u16 w1 = e1000_eeprom_read(1);
    u16 w2 = e1000_eeprom_read(2);
    u8 mac[6] = { (u8)w0, (u8)(w0 >> 8), (u8)w1, (u8)(w1 >> 8), (u8)w2, (u8)(w2 >> 8) };
    int valid = 1, all0 = 1, allf = 1;
    for (int i = 0; i < 6; i++) {
        if (mac[i] != 0) all0 = 0;
        if (mac[i] != 0xff) allf = 0;
    }
    if (all0 || allf) {
        u32 ral = e1000_read(E1000_REG_RAL);
        u32 rah = e1000_read(E1000_REG_RAH);
        mac[0] = (u8)ral; mac[1] = (u8)(ral >> 8);
        mac[2] = (u8)(ral >> 16); mac[3] = (u8)(ral >> 24);
        mac[4] = (u8)rah; mac[5] = (u8)(rah >> 8);
        valid = 0;
        for (int i = 0; i < 6; i++) if (mac[i]) valid = 1;
    }
    if (!valid) {
        mac[0] = 0x52; mac[1] = 0x54; mac[2] = 0x00;
        mac[3] = 0x12; mac[4] = 0x34; mac[5] = 0x56;
    }
    memcpy(net_mac, mac, 6);
    u32 ral = (u32)mac[0] | ((u32)mac[1] << 8) | ((u32)mac[2] << 16) | ((u32)mac[3] << 24);
    u32 rah = (u32)mac[4] | ((u32)mac[5] << 8) | (1u << 31);
    e1000_write(E1000_REG_RAL, ral);
    e1000_write(E1000_REG_RAH, rah);
}

static int e1000_init(void)
{
    u8 found_dev = 0, found_fn = 0;
    u32 bar0 = 0;
    for (u8 dev = 0; dev < 32 && !found_dev; dev++) {
        for (u8 fn = 0; fn < 8; fn++) {
            u32 id = pci_read32(0, dev, fn, 0);
            u16 vendor = (u16)(id & 0xffff);
            u16 device = (u16)(id >> 16);
            if (vendor == 0x8086 && device == 0x100e) {
                found_dev = dev; found_fn = fn;
                bar0 = pci_read32(0, dev, fn, 0x10);
                break;
            }
        }
    }
    if (!found_dev) return -1;
    u32 cmd = pci_read32(0, found_dev, found_fn, 0x04);
    cmd = (cmd & 0xffff0000u) | ((cmd & 0xffffu) | 0x6u);
    pci_write32(0, found_dev, found_fn, 0x04, cmd);
    bar0 &= ~0xFu;
    if (!bar0) return -1;
    e1000_mmio = (volatile u32 *)phys_to_virt((u64)bar0);

    /* Reset device. */
    e1000_write(E1000_REG_IMC, 0xffffffffu);
    (void)e1000_read(E1000_REG_ICR);
    e1000_write(E1000_REG_CTRL, e1000_read(E1000_REG_CTRL) | (1u << 26));
    for (int i = 0; i < 100000; i++) {
        if (!(e1000_read(E1000_REG_CTRL) & (1u << 26))) break;
    }
    e1000_write(E1000_REG_IMC, 0xffffffffu);
    (void)e1000_read(E1000_REG_ICR);

    u64 rx_ring_pa = pmm_alloc_page();
    u64 tx_ring_pa = pmm_alloc_page();
    u64 rx_bufs_pa = pmm_alloc_pages(32);
    u64 tx_bufs_pa = pmm_alloc_pages(32);
    if (!rx_ring_pa || !tx_ring_pa || !rx_bufs_pa || !tx_bufs_pa) return -1;
    e1000_rx_ring_pa = rx_ring_pa;
    e1000_tx_ring_pa = tx_ring_pa;
    e1000_rx_bufs_pa = rx_bufs_pa;
    e1000_tx_bufs_pa = tx_bufs_pa;
    e1000_rx_ring = (struct e1000_rx_desc *)phys_to_virt(rx_ring_pa);
    e1000_tx_ring = (struct e1000_tx_desc *)phys_to_virt(tx_ring_pa);
    e1000_rx_bufs = (u8 *)phys_to_virt(rx_bufs_pa);
    e1000_tx_bufs = (u8 *)phys_to_virt(tx_bufs_pa);
    memset(e1000_rx_ring, 0, PAGE_SIZE);
    memset(e1000_tx_ring, 0, PAGE_SIZE);
    memset(e1000_tx_used, 0, sizeof(e1000_tx_used));

    e1000_read_mac();
    for (u32 i = 0; i < 128; i++) e1000_write(E1000_REG_MTA + i * 4, 0);

    for (int i = 0; i < E1000_RING; i++) {
        e1000_rx_ring[i].addr = e1000_rx_bufs_pa + (u64)i * E1000_BUF_SIZE;
        e1000_rx_ring[i].status = 0;
    }
    e1000_rx_cur = 0;
    e1000_tx_cur = 0;
    e1000_write(E1000_REG_RDBAL, (u32)e1000_rx_ring_pa);
    e1000_write(E1000_REG_RDBAH, 0);
    e1000_write(E1000_REG_RDLEN, E1000_RING * 16);
    e1000_write(E1000_REG_RDH, 0);
    e1000_write(E1000_REG_RDT, E1000_RING - 1);
    e1000_write(E1000_REG_TDBAL, (u32)e1000_tx_ring_pa);
    e1000_write(E1000_REG_TDBAH, 0);
    e1000_write(E1000_REG_TDLEN, E1000_RING * 16);
    e1000_write(E1000_REG_TDH, 0);
    e1000_write(E1000_REG_TDT, 0);
    e1000_write(E1000_REG_TIPG, 0x0060200A);
    e1000_write(E1000_REG_RCTL, 0x2u | (1u << 15) | (1u << 26));
    e1000_write(E1000_REG_TCTL, 0x2u | 0x8u | (0x10u << 4) | (0x40u << 12));
    e1000_write(E1000_REG_CTRL, e1000_read(E1000_REG_CTRL) | (1u << 6));
    e1000_present = 1;
    kprintf("[net] e1000 at %x mac=%02x:%02x:%02x:%02x:%02x:%02x\n",
            bar0, net_mac[0], net_mac[1], net_mac[2], net_mac[3], net_mac[4], net_mac[5]);
    return 0;
}

static int e1000_tx_frame(const void *frame, int len)
{
    if (!e1000_present || len <= 0 || len > 1518) return -1;
    u32 idx = e1000_tx_cur;
    if (e1000_tx_used[idx]) {
        int ok = 0;
        for (int i = 0; i < 200000; i++) {
            if (e1000_tx_ring[idx].status & 1u) { ok = 1; break; }
            cpu_relax();
        }
        if (!ok) return -1;
    }
    u8 *buf = e1000_tx_bufs + idx * E1000_BUF_SIZE;
    memcpy(buf, frame, (size_t)len);
    e1000_tx_ring[idx].addr = e1000_tx_bufs_pa + (u64)idx * E1000_BUF_SIZE;
    e1000_tx_ring[idx].length = (u16)len;
    e1000_tx_ring[idx].cso = 0;
    e1000_tx_ring[idx].cmd = 0x0B; /* EOP | IFCS | RS */
    e1000_tx_ring[idx].status = 0;
    e1000_tx_ring[idx].css = 0;
    e1000_tx_ring[idx].special = 0;
    asm volatile("" ::: "memory");
    e1000_tx_used[idx] = 1;
    e1000_tx_cur = (idx + 1) % E1000_RING;
    e1000_write(E1000_REG_TDT, e1000_tx_cur);
    return 0;
}

/* ---------------- ARP ---------------- */
struct arp_entry {
    u32 ip;
    u8 mac[ETH_ALEN];
    int valid;
    u64 updated;
};

#define ARP_CACHE 16
#define ARP_PENDING 8
struct pending_pkt {
    int used;
    u32 next_hop;
    u16 len;
    u64 last_req;
    u8 data[ETH_MTU];
};

static struct arp_entry arp_cache[ARP_CACHE];
static struct pending_pkt arp_pending[ARP_PENDING];

static void eth_send_raw(const u8 *dst_mac, u16 ethertype, const void *payload, u32 len)
{
    u8 frame[ETH_HLEN + ETH_MTU + 16];
    if (len > ETH_MTU) return;
    struct eth_hdr *eh = (struct eth_hdr *)frame;
    memcpy(eh->dst, dst_mac, ETH_ALEN);
    memcpy(eh->src, net_mac, ETH_ALEN);
    eh->type = htons16(ethertype);
    memcpy(frame + ETH_HLEN, payload, len);
    u32 total = ETH_HLEN + len;
    if (total < 60) {
        memset(frame + total, 0, 60 - total);
        total = 60;
    }
    e1000_tx_frame(frame, (int)total);
}

static struct arp_entry *arp_find(u32 ip)
{
    for (int i = 0; i < ARP_CACHE; i++) {
        if (arp_cache[i].valid && arp_cache[i].ip == ip) return &arp_cache[i];
    }
    return NULL;
}

static void arp_learn(u32 ip, const u8 *mac)
{
    int free_idx = -1;
    for (int i = 0; i < ARP_CACHE; i++) {
        if (arp_cache[i].valid && arp_cache[i].ip == ip) {
            memcpy(arp_cache[i].mac, mac, ETH_ALEN);
            arp_cache[i].updated = jiffies;
            return;
        }
        if (!arp_cache[i].valid && free_idx < 0) free_idx = i;
    }
    if (free_idx < 0) free_idx = 0;
    arp_cache[free_idx].ip = ip;
    memcpy(arp_cache[free_idx].mac, mac, ETH_ALEN);
    arp_cache[free_idx].valid = 1;
    arp_cache[free_idx].updated = jiffies;
}

static void arp_send_request(u32 ip)
{
    struct arp_hdr a;
    memset(&a, 0, sizeof(a));
    a.htype = htons16(1);
    a.ptype = htons16(0x0800);
    a.hlen = 6;
    a.plen = 4;
    a.oper = htons16(1);
    memcpy(a.sha, net_mac, ETH_ALEN);
    a.spa = htonl32(NET_IP);
    a.tpa = htonl32(ip);
    u8 bcast[ETH_ALEN] = { 0xff, 0xff, 0xff, 0xff, 0xff, 0xff };
    eth_send_raw(bcast, ETH_TYPE_ARP, &a, sizeof(a));
}

static void arp_send_reply(const u8 *dst_mac, u32 dst_ip)
{
    struct arp_hdr a;
    memset(&a, 0, sizeof(a));
    a.htype = htons16(1);
    a.ptype = htons16(0x0800);
    a.hlen = 6;
    a.plen = 4;
    a.oper = htons16(2);
    memcpy(a.sha, net_mac, ETH_ALEN);
    a.spa = htonl32(NET_IP);
    memcpy(a.tha, dst_mac, ETH_ALEN);
    a.tpa = htonl32(dst_ip);
    eth_send_raw(dst_mac, ETH_TYPE_ARP, &a, sizeof(a));
}

static void arp_flush_pending(u32 ip, const u8 *mac)
{
    for (int i = 0; i < ARP_PENDING; i++) {
        if (!arp_pending[i].used || arp_pending[i].next_hop != ip) continue;
        eth_send_raw(mac, ETH_TYPE_IP, arp_pending[i].data, arp_pending[i].len);
        arp_pending[i].used = 0;
    }
}

static void arp_input(const u8 *data, u32 len)
{
    if (len < sizeof(struct arp_hdr)) return;
    const struct arp_hdr *a = (const struct arp_hdr *)data;
    if (ntohs16(a->htype) != 1 || ntohs16(a->ptype) != 0x0800 ||
        a->hlen != 6 || a->plen != 4) return;
    u16 oper = ntohs16(a->oper);
    u32 spa = ntohl32(a->spa);
    u32 tpa = ntohl32(a->tpa);
    if (oper == 1 && tpa == NET_IP) {
        arp_learn(spa, a->sha);
        arp_send_reply(a->sha, spa);
        arp_flush_pending(spa, a->sha);
    } else if (oper == 2) {
        arp_learn(spa, a->sha);
        arp_flush_pending(spa, a->sha);
    }
}

static void eth_send_ip_packet(u32 next_hop, const u8 *ip_pkt, u16 len)
{
    struct arp_entry *e = arp_find(next_hop);
    if (e) {
        eth_send_raw(e->mac, ETH_TYPE_IP, ip_pkt, len);
        return;
    }
    int slot = -1;
    for (int i = 0; i < ARP_PENDING; i++) {
        if (arp_pending[i].used && arp_pending[i].next_hop == next_hop) { slot = i; break; }
        if (!arp_pending[i].used && slot < 0) slot = i;
    }
    if (slot < 0) slot = 0;
    if (len <= ETH_MTU) {
        arp_pending[slot].used = 1;
        arp_pending[slot].next_hop = next_hop;
        arp_pending[slot].len = len;
        memcpy(arp_pending[slot].data, ip_pkt, len);
    }
    u64 now = jiffies;
    if (!arp_pending[slot].last_req || now - arp_pending[slot].last_req > 20) {
        arp_pending[slot].last_req = now;
        arp_send_request(next_hop);
    }
}

/* ---------------- IPv4 ---------------- */
static u16 ip_id_counter;

static int ip_send(u32 dst_ip, u8 proto, const void *payload, u16 len)
{
    if (!e1000_present) return -ENETUNREACH;
    if ((u32)len + 20 > ETH_MTU) return -EMSGSIZE;
    u8 pkt[ETH_MTU + 16];
    struct ip_hdr *ih = (struct ip_hdr *)pkt;
    memset(ih, 0, sizeof(*ih));
    ih->ver_ihl = 0x45;
    ih->tot_len = htons16((u16)(20 + len));
    ih->id = htons16(++ip_id_counter);
    ih->frag_off = htons16(0x4000);
    ih->ttl = 64;
    ih->proto = proto;
    ih->saddr = htonl32(NET_IP);
    ih->daddr = htonl32(dst_ip);
    ih->check = 0;
    ih->check = htons16(csum_fold(csum_partial(0, ih, 20)));
    memcpy(pkt + 20, payload, len);
    u16 total = (u16)(20 + len);
    if (dst_ip == NET_IP || (dst_ip & 0xff000000u) == 0x7f000000u) {
        /* loopback: feed directly into IPv4 input */
        return 0;
    }
    u32 next_hop = ((dst_ip & NET_NETMASK) == (NET_IP & NET_NETMASK)) ? dst_ip : NET_GATEWAY;
    eth_send_ip_packet(next_hop, pkt, total);
    return 0;
}

/* forward */
static void ip_input(const u8 *data, u32 len);

static void eth_input(const u8 *data, u32 len)
{
    if (len < ETH_HLEN) return;
    const struct eth_hdr *eh = (const struct eth_hdr *)data;
    int for_us = 1;
    for (int i = 0; i < ETH_ALEN; i++) {
        if (eh->dst[i] != net_mac[i]) { for_us = 0; break; }
    }
    if (!for_us) {
        int bcast = 1;
        for (int i = 0; i < ETH_ALEN; i++) if (eh->dst[i] != 0xff) { bcast = 0; break; }
        if (!bcast) return;
    }
    u16 type = ntohs16(eh->type);
    const u8 *payload = data + ETH_HLEN;
    u32 plen = len - ETH_HLEN;
    if (type == ETH_TYPE_ARP) arp_input(payload, plen);
    else if (type == ETH_TYPE_IP) ip_input(payload, plen);
}

static void ip_input(const u8 *data, u32 len)
{
    if (len < 20) return;
    const struct ip_hdr *ih = (const struct ip_hdr *)data;
    if ((ih->ver_ihl >> 4) != 4) return;
    u32 ihl = (ih->ver_ihl & 0x0f) * 4u;
    if (ihl < 20 || ihl > len) return;
    u16 tot = ntohs16(ih->tot_len);
    if (tot < ihl || tot > len) return;
    if (csum_fold(csum_partial(0, data, ihl)) != 0) return;
    u32 dst = ntohl32(ih->daddr);
    if (dst != NET_IP && dst != 0xffffffffu) return;
    if ((ntohs16(ih->frag_off) & 0x3fffu) != 0) return; /* no fragments */
    const u8 *payload = data + ihl;
    u32 plen = tot - ihl;
    if (ih->proto == IPPROTO_UDP) {
        extern void udp_input(const struct ip_hdr *ih, const u8 *data, u32 len);
        udp_input(ih, payload, plen);
    } else if (ih->proto == IPPROTO_TCP) {
        extern void tcp_input(const struct ip_hdr *ih, const u8 *data, u32 len);
        tcp_input(ih, payload, plen);
    }
}

/* ---------------- sockets ---------------- */
#define SOCK_RECV_CAP 131072
#define SOCK_SEND_CAP 65536
#define DG_CAP 16
#define DG_DATA_MAX 2048

struct dgram {
    u16 from_port;
    u16 len;
    u32 from_ip;
    u8 data[DG_DATA_MAX];
};

enum {
    TCP_CLOSED = 0,
    TCP_SYN_SENT,
    TCP_ESTABLISHED,
    TCP_FIN_WAIT_1,
    TCP_FIN_WAIT_2,
    TCP_CLOSE_WAIT,
    TCP_CLOSING,
    TCP_LAST_ACK,
    TCP_TIME_WAIT,
};

struct socket {
    struct socket *next;
    struct inode *ino;
    int domain;
    int type;
    int protocol;
    int tcp_state;
    int error; /* -errno */
    u32 local_ip;
    u16 local_port;
    u32 remote_ip;
    u16 remote_port;
    int connected;
    int shut_rd;
    int shut_wr;
    int peer_eof;
    int chan;

    /* UDP */
    struct dgram *dgrams;
    int dg_head, dg_tail, dg_count;

    /* TCP */
    u8 *recv_buf;
    u32 recv_cap, recv_head, recv_len;
    u8 *send_buf;
    u32 send_cap, send_len;
    u32 snd_una, snd_nxt, snd_wnd, rcv_nxt, iss;
    u16 peer_mss;
    u64 last_tx_tick;
    u32 fin_seq;
    int fin_sent, fin_pending, fin_acked;
    u16 last_adv_wnd;
    u64 connect_deadline;
    int syn_retries;
};

static struct socket *sock_list;
static u16 next_ephemeral_port = 49152;

#ifndef AF_INET
#define AF_UNIX 1
#define AF_INET 2
#define AF_INET6 10
#define AF_NETLINK 16
#endif
#ifndef SOCK_STREAM
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define SOCK_RAW 3
#define SOCK_RDM 4
#define SOCK_SEQPACKET 5
#endif
#ifndef SOL_SOCKET
#define SOL_SOCKET 1
#define SO_REUSEADDR 2
#define SO_TYPE 3
#define SO_ERROR 4
#define SO_SNDBUF 7
#define SO_RCVBUF 8
#define SO_KEEPALIVE 9
#define SO_REUSEPORT 15
#define SO_PROTOCOL 38
#define SO_DOMAIN 39
#endif

static u16 pick_ephemeral_port(void)
{
    for (int tries = 0; tries < 4096; tries++) {
        u16 p = next_ephemeral_port++;
        if (next_ephemeral_port < 49152) next_ephemeral_port = 49152;
        int used = 0;
        for (struct socket *s = sock_list; s; s = s->next) {
            if (s->local_port == p) { used = 1; break; }
        }
        if (!used) return p;
    }
    return next_ephemeral_port++;
}

static struct socket *sock_of(struct file *f)
{
    if (!f || !f->inode || !S_ISSOCK(f->inode->mode) ||
        f->inode->rdev != DEVT_SOCKET) return NULL;
    return (struct socket *)f->inode->priv;
}

static inline u32 ring_index(u32 seq, u32 cap) { return seq & (cap - 1); }

static void sock_bump(struct socket *s)
{
    if (s && s->ino) s->ino->poll_seq++;
    if (s) wakeup(&s->chan);
}

static u32 tcp_adv_window(struct socket *s)
{
    if (!s) return 0;
    u32 freeb = s->recv_cap - s->recv_len;
    if (freeb > 65535) freeb = 65535;
    return freeb;
}

static struct socket *tcp_lookup(u16 lport, u16 rport, u32 rip)
{
    for (struct socket *s = sock_list; s; s = s->next) {
        if (s->type != SOCK_STREAM) continue;
        if (s->local_port != lport) continue;
        if (s->remote_port != 0 && (s->remote_port != rport || s->remote_ip != rip))
            continue;
        if (s->tcp_state == TCP_CLOSED) continue;
        return s;
    }
    return NULL;
}

static void tcp_send_raw(struct socket *s, u32 seq, u8 flags, u32 ack,
                         const u8 *payload, u32 plen, int with_mss)
{
    if (!s || !e1000_present) return;
    u8 seg[1600];
    u32 hlen = 20 + (with_mss ? 4 : 0);
    u32 total = hlen + plen;
    if (total > 1480) return;
    struct tcp_hdr *th = (struct tcp_hdr *)seg;
    memset(th, 0, hlen);
    th->sport = htons16(s->local_port);
    th->dport = htons16(s->remote_port);
    th->seq = htonl32(seq);
    th->ack = htonl32(ack);
    th->off = (u8)((hlen / 4) << 4);
    th->flags = flags;
    u32 wnd = tcp_adv_window(s);
    s->last_adv_wnd = (u16)wnd;
    th->window = htons16((u16)wnd);
    th->check = 0;
    th->urg = 0;
    if (with_mss) {
        seg[20] = 2; seg[21] = 4;
        u16 mss = htons16(1460);
        memcpy(seg + 22, &mss, 2);
    }
    if (plen) memcpy(seg + hlen, payload, plen);
    u32 src_net = htonl32(NET_IP);
    u32 dst_net = htonl32(s->remote_ip);
    u32 sum = csum_pseudo(0, src_net, dst_net, IPPROTO_TCP, (u16)total);
    sum = csum_partial(sum, seg, total);
    th->check = htons16(csum_fold(sum));
    ip_send(s->remote_ip, IPPROTO_TCP, seg, (u16)total);
}

static void tcp_send_ack(struct socket *s)
{
    if (!s) return;
    if (s->tcp_state == TCP_CLOSED) return;
    tcp_send_raw(s, s->snd_nxt, TCP_ACK, s->rcv_nxt, NULL, 0, 0);
}

static void tcp_send_rst(struct socket *s)
{
    if (!s || !e1000_present) return;
    tcp_send_raw(s, s->snd_nxt, TCP_RST | TCP_ACK, s->rcv_nxt, NULL, 0, 0);
}

static void tcp_output(struct socket *s)
{
    if (!s || s->type != SOCK_STREAM) return;
    if (s->tcp_state == TCP_SYN_SENT || s->tcp_state == TCP_CLOSED ||
        s->tcp_state == TCP_TIME_WAIT) return;
    for (;;) {
        u32 data_end = s->snd_una + s->send_len;
        u32 unsent = data_end > s->snd_nxt ? data_end - s->snd_nxt : 0;
        if (!unsent) {
            if (s->fin_pending && !s->fin_sent) {
                s->fin_seq = s->snd_nxt;
                tcp_send_raw(s, s->snd_nxt, TCP_FIN | TCP_ACK, s->rcv_nxt, NULL, 0, 0);
                s->snd_nxt++;
                s->fin_sent = 1;
                s->fin_pending = 0;
                s->last_tx_tick = jiffies;
                if (s->tcp_state == TCP_ESTABLISHED) s->tcp_state = TCP_FIN_WAIT_1;
                else if (s->tcp_state == TCP_CLOSE_WAIT) s->tcp_state = TCP_LAST_ACK;
                sock_bump(s);
            }
            break;
        }
        u32 wnd_end = s->snd_una + s->snd_wnd;
        if (s->snd_nxt >= wnd_end) break;
        u32 chunk = unsent;
        u32 avail = wnd_end - s->snd_nxt;
        if (chunk > avail) chunk = avail;
        u16 mss = s->peer_mss ? s->peer_mss : 536;
        if (mss > 1460) mss = 1460;
        if (chunk > mss) chunk = mss;
        if (!chunk) break;
        u8 tmp[1460];
        u32 off = ring_index(s->snd_nxt, s->send_cap);
        u32 first = s->send_cap - off;
        if (first > chunk) first = chunk;
        memcpy(tmp, s->send_buf + off, first);
        if (first < chunk) memcpy(tmp + first, s->send_buf, chunk - first);
        tcp_send_raw(s, s->snd_nxt, TCP_ACK | TCP_PSH, s->rcv_nxt, tmp, chunk, 0);
        s->snd_nxt += chunk;
        s->last_tx_tick = jiffies;
    }
}

static void tcp_parse_options(struct socket *s, const u8 *opt, u32 optlen)
{
    u32 i = 0;
    while (i < optlen) {
        u8 kind = opt[i];
        if (kind == 0) break;
        if (kind == 1) { i++; continue; }
        if (i + 1 >= optlen) break;
        u8 len = opt[i + 1];
        if (len < 2 || i + len > optlen) break;
        if (kind == 2 && len == 4) {
            u16 m = (u16)((opt[i + 2] << 8) | opt[i + 3]);
            if (m >= 64) s->peer_mss = m > 1460 ? 1460 : m;
        }
        i += len;
    }
}

static void tcp_on_ack_advance(struct socket *s)
{
    if (s->fin_sent && !s->fin_acked && s->snd_una >= s->fin_seq + 1) {
        s->fin_acked = 1;
        if (s->tcp_state == TCP_FIN_WAIT_1)
            s->tcp_state = s->peer_eof ? TCP_TIME_WAIT : TCP_FIN_WAIT_2;
        else if (s->tcp_state == TCP_CLOSING)
            s->tcp_state = TCP_TIME_WAIT;
        else if (s->tcp_state == TCP_LAST_ACK)
            s->tcp_state = TCP_CLOSED;
    }
}

void tcp_input(const struct ip_hdr *ih, const u8 *data, u32 len)
{
    if (len < 20) return;
    const struct tcp_hdr *th = (const struct tcp_hdr *)data;
    u32 hlen = (u32)(th->off >> 4) * 4u;
    if (hlen < 20 || hlen > len) return;
    u32 sum = csum_pseudo(0, ih->saddr, ih->daddr, IPPROTO_TCP, (u16)len);
    if (csum_fold(csum_partial(sum, data, len)) != 0) return;
    u16 lport = ntohs16(th->dport);
    u16 rport = ntohs16(th->sport);
    u32 rip = ntohl32(ih->saddr);
    u8 flags = th->flags;
    u32 seq = ntohl32(th->seq);
    u32 ack = ntohl32(th->ack);
    u16 win = ntohs16(th->window);
    const u8 *payload = data + hlen;
    u32 plen = len - hlen;

    struct socket *s = tcp_lookup(lport, rport, rip);
    if (!s) return;

    if (s->tcp_state == TCP_SYN_SENT) {
        if ((flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK) && ack == s->snd_nxt) {
            s->peer_mss = 536;
            if (hlen > 20) tcp_parse_options(s, data + 20, hlen - 20);
            s->rcv_nxt = seq + 1;
            s->snd_una = ack;
            s->snd_nxt = ack;
            s->snd_wnd = win;
            s->tcp_state = TCP_ESTABLISHED;
            s->last_tx_tick = jiffies;
            s->syn_retries = 0;
            sock_bump(s);
            tcp_send_ack(s);
        } else if (flags & TCP_RST) {
            s->error = -ECONNREFUSED;
            s->tcp_state = TCP_CLOSED;
            s->peer_eof = 1;
            sock_bump(s);
        }
        return;
    }
    if (s->tcp_state == TCP_CLOSED) return;
    if (s->tcp_state == TCP_TIME_WAIT) {
        if (flags & TCP_FIN) tcp_send_ack(s);
        return;
    }
    if (flags & TCP_RST) {
        s->error = -ECONNRESET;
        s->tcp_state = TCP_CLOSED;
        s->peer_eof = 1;
        sock_bump(s);
        return;
    }
    if (flags & TCP_SYN) {
        /* unexpected SYN in established connection: ACK it */
        tcp_send_ack(s);
        return;
    }
    if (flags & TCP_ACK) {
        if (ack > s->snd_una && ack <= s->snd_nxt) {
            u32 newly = ack - s->snd_una;
            u32 data_acked = newly;
            if (data_acked > s->send_len) data_acked = s->send_len;
            s->send_len -= data_acked;
            s->snd_una = ack;
            s->snd_wnd = win;
            s->last_tx_tick = jiffies;
            s->syn_retries = 0;
            tcp_on_ack_advance(s);
            sock_bump(s);
            tcp_output(s);
        } else if (ack == s->snd_una) {
            s->snd_wnd = win;
        }
    }

    if (plen > 0) {
        if (seq == s->rcv_nxt) {
            u32 space = s->recv_cap - s->recv_len;
            u32 take = plen > space ? space : plen;
            if (take > 0) {
                u32 off = ring_index(s->recv_head + s->recv_len, s->recv_cap);
                u32 first = s->recv_cap - off;
                if (first > take) first = take;
                memcpy(s->recv_buf + off, payload, first);
                if (first < take) memcpy(s->recv_buf, payload + first, take - first);
                s->recv_len += take;
                s->rcv_nxt += take;
                sock_bump(s);
            }
            if (take < plen) {
                tcp_send_ack(s);
                return;
            }
        } else if (seq < s->rcv_nxt) {
            u32 overlap = s->rcv_nxt - seq;
            if (overlap < plen) {
                u32 newlen = plen - overlap;
                u32 space = s->recv_cap - s->recv_len;
                u32 take = newlen > space ? space : newlen;
                if (take > 0) {
                    const u8 *src = payload + overlap;
                    u32 off = ring_index(s->recv_head + s->recv_len, s->recv_cap);
                    u32 first = s->recv_cap - off;
                    if (first > take) first = take;
                    memcpy(s->recv_buf + off, src, first);
                    if (first < take) memcpy(s->recv_buf, src + first, take - first);
                    s->recv_len += take;
                    s->rcv_nxt += take;
                    sock_bump(s);
                }
            }
            tcp_send_ack(s);
        } else {
            tcp_send_ack(s);
        }
    }

    if (flags & TCP_FIN) {
        u32 fin_seq = seq + plen;
        if (fin_seq == s->rcv_nxt) {
            s->rcv_nxt++;
            s->peer_eof = 1;
            if (s->tcp_state == TCP_ESTABLISHED) s->tcp_state = TCP_CLOSE_WAIT;
            else if (s->tcp_state == TCP_FIN_WAIT_1)
                s->tcp_state = s->fin_acked ? TCP_TIME_WAIT : TCP_CLOSING;
            else if (s->tcp_state == TCP_FIN_WAIT_2) s->tcp_state = TCP_TIME_WAIT;
            sock_bump(s);
            tcp_send_ack(s);
        } else if (fin_seq < s->rcv_nxt) {
            tcp_send_ack(s);
        }
    } else if (plen > 0) {
        tcp_send_ack(s);
    }
}

static int tcp_connect_start(struct socket *s, u32 rip, u16 rport)
{
    if (s->local_port == 0) s->local_port = pick_ephemeral_port();
    if (s->local_ip == 0) s->local_ip = NET_IP;
    s->remote_ip = rip;
    s->remote_port = rport;
    s->connected = 1;
    s->error = 0;
    s->tcp_state = TCP_SYN_SENT;
    s->syn_retries = 0;
    s->iss = (u32)rdtsc() ^ (jiffies * 2654435761u);
    s->snd_una = s->iss;
    s->snd_nxt = s->iss + 1;
    s->snd_wnd = 65535;
    s->rcv_nxt = 0;
    s->peer_mss = 1460;
    s->send_len = 0;
    s->recv_head = s->recv_len = 0;
    s->peer_eof = 0;
    s->fin_sent = s->fin_pending = s->fin_acked = 0;
    s->last_tx_tick = jiffies;
    s->connect_deadline = jiffies + 20 * HZ;
    tcp_send_raw(s, s->iss, TCP_SYN, 0, NULL, 0, 1);
    if (s->ino) s->ino->poll_seq++;
    return 0;
}

/* ---------------- UDP ---------------- */
void udp_input(const struct ip_hdr *ih, const u8 *data, u32 len)
{
    if (len < 8) return;
    const struct udp_hdr *uh = (const struct udp_hdr *)data;
    u16 sport = ntohs16(uh->sport), dport = ntohs16(uh->dport);
    u16 ulen = ntohs16(uh->len);
    if (ulen < 8 || ulen > len) return;
    u32 sip = ntohl32(ih->saddr);
    u32 paylen = ulen - 8;
    if (paylen > DG_DATA_MAX) paylen = DG_DATA_MAX;
    for (struct socket *s = sock_list; s; s = s->next) {
        if (s->type != SOCK_DGRAM) continue;
        if (s->local_port != dport) continue;
        if (s->connected && (s->remote_ip != sip || s->remote_port != sport)) continue;
        if (!s->dgrams || s->dg_count >= DG_CAP) continue;
        struct dgram *dg = &s->dgrams[s->dg_tail];
        dg->from_ip = sip;
        dg->from_port = sport;
        dg->len = (u16)paylen;
        memcpy(dg->data, data + 8, paylen);
        s->dg_tail = (s->dg_tail + 1) % DG_CAP;
        s->dg_count++;
        sock_bump(s);
        return;
    }
}

static int udp_send_packet(struct socket *s, u32 dst_ip, u16 dst_port,
                           const u8 *buf, u32 len)
{
    if (!e1000_present) return -ENETUNREACH;
    if (len > 1472) return -EMSGSIZE;
    if (s->local_port == 0) s->local_port = pick_ephemeral_port();
    if (s->local_ip == 0) s->local_ip = NET_IP;
    u8 pkt[1480];
    struct udp_hdr *uh = (struct udp_hdr *)pkt;
    uh->sport = htons16(s->local_port);
    uh->dport = htons16(dst_port);
    uh->len = htons16((u16)(8 + len));
    uh->check = 0;
    memcpy(pkt + 8, buf, len);
    u32 src_net = htonl32(NET_IP);
    u32 dst_net = htonl32(dst_ip);
    u32 sum = csum_pseudo(0, src_net, dst_net, IPPROTO_UDP, (u16)(8 + len));
    sum = csum_partial(sum, pkt, 8 + len);
    u16 ck = csum_fold(sum);
    if (ck == 0) ck = 0xffff;
    uh->check = htons16(ck);
    int r = ip_send(dst_ip, IPPROTO_UDP, pkt, (u16)(8 + len));
    return r < 0 ? r : (int)len;
}

/* ---------------- socket public helpers ---------------- */
static void socket_inode_release(struct inode *inode)
{
    struct socket *s = inode->priv;
    if (s) {
        /* unlink from socket list */
        struct socket **pp = &sock_list;
        while (*pp && *pp != s) pp = &(*pp)->next;
        if (*pp) *pp = s->next;
        if (s->type == SOCK_STREAM &&
            (s->tcp_state == TCP_ESTABLISHED || s->tcp_state == TCP_CLOSE_WAIT ||
             s->tcp_state == TCP_FIN_WAIT_1 || s->tcp_state == TCP_FIN_WAIT_2)) {
            if (s->send_len > 0) tcp_send_rst(s);
            else tcp_send_raw(s, s->snd_nxt, TCP_FIN | TCP_ACK, s->rcv_nxt, NULL, 0, 0);
        }
        kfree(s->dgrams);
        kfree(s->recv_buf);
        kfree(s->send_buf);
        kfree(s);
        inode->priv = NULL;
    }
    kfree(inode->name);
    kfree(inode);
}

static struct fs_ops socket_ops = {
    .release = socket_inode_release,
};

int socket_create(struct file **out, int domain, int type, int protocol, int nonblock)
{
    if (domain != AF_INET) return -EAFNOSUPPORT;
    if (type != SOCK_STREAM && type != SOCK_DGRAM) return -EPROTONOSUPPORT;
    if (protocol == 0) protocol = (type == SOCK_STREAM) ? IPPROTO_TCP : IPPROTO_UDP;
    if (type == SOCK_STREAM && protocol != IPPROTO_TCP) return -EPROTONOSUPPORT;
    if (type == SOCK_DGRAM && protocol != IPPROTO_UDP) return -EPROTONOSUPPORT;

    struct inode *ino = inode_alloc(S_IFSOCK | 0777, &socket_ops);
    if (!ino) return -ENOMEM;
    struct socket *s = kzalloc(sizeof(*s));
    if (!s) { inode_deref(ino); return -ENOMEM; }
    s->domain = domain;
    s->type = type;
    s->protocol = protocol;
    s->tcp_state = TCP_CLOSED;
    s->ino = ino;
    s->local_ip = NET_IP;
    s->peer_mss = 1460;
    if (type == SOCK_STREAM) {
        s->recv_cap = SOCK_RECV_CAP;
        s->send_cap = SOCK_SEND_CAP;
        s->recv_buf = kmalloc(s->recv_cap);
        s->send_buf = kmalloc(s->send_cap);
        if (!s->recv_buf || !s->send_buf) {
            kfree(s->recv_buf); kfree(s->send_buf); kfree(s);
            ino->priv = NULL;
            inode_deref(ino);
            return -ENOMEM;
        }
    } else {
        s->dgrams = kmalloc(sizeof(struct dgram) * DG_CAP);
        if (!s->dgrams) {
            kfree(s);
            ino->priv = NULL;
            inode_deref(ino);
            return -ENOMEM;
        }
    }
    ino->rdev = DEVT_SOCKET;
    ino->priv = s;
    s->next = sock_list;
    sock_list = s;
    int flags = O_RDWR | (nonblock ? O_NONBLOCK : 0);
    struct file *f = file_alloc(ino, flags);
    inode_deref(ino);
    if (!f) return -ENOMEM;
    *out = f;
    return 0;
}

int socket_is(struct file *f)
{
    return sock_of(f) != NULL;
}

static u32 sockaddr_ip(u64 uaddr, int alen, u16 *port, int *err)
{
    if (alen < 16) { *err = -EINVAL; return 0; }
    u8 sa[16];
    if (copy_from_user(sa, (const void *)uaddr, 16) < 0) { *err = -EFAULT; return 0; }
    u16 fam;
    memcpy(&fam, sa, 2);
    if (fam != AF_INET) { *err = -EAFNOSUPPORT; return 0; }
    u16 p;
    memcpy(&p, sa + 2, 2);
    *port = ntohs16(p);
    u32 ip;
    memcpy(&ip, sa + 4, 4);
    *err = 0;
    return ntohl32(ip);
}

static int sock_write_user(struct socket *s, struct file *f, u64 ubuf, size_t len, int flags);
static ssize_t sock_read_user(struct socket *s, struct file *f, u64 ubuf, size_t len, int flags);

int socket_connect_user(struct file *f, u64 uaddr, int alen)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    if (s->type == SOCK_DGRAM) {
        if (alen <= 0) {
            s->remote_ip = 0; s->remote_port = 0; s->connected = 0;
            return 0;
        }
        int err = 0; u16 port = 0;
        u32 ip = sockaddr_ip(uaddr, alen, &port, &err);
        if (err) return err;
        s->remote_ip = ip; s->remote_port = port; s->connected = 1;
        if (s->local_port == 0) s->local_port = pick_ephemeral_port();
        return 0;
    }
    if (s->tcp_state != TCP_CLOSED) {
        if (s->tcp_state == TCP_SYN_SENT) return -EALREADY;
        return -EISCONN;
    }
    int err = 0; u16 port = 0;
    u32 ip = sockaddr_ip(uaddr, alen, &port, &err);
    if (err) return err;
    tcp_connect_start(s, ip, port);
    if (f->flags & O_NONBLOCK) return -EINPROGRESS;
    while (s->tcp_state == TCP_SYN_SENT) {
        net_poll();
        if (s->tcp_state != TCP_SYN_SENT) break;
        if (jiffies >= s->connect_deadline) {
            s->error = -ETIMEDOUT;
            s->tcp_state = TCP_CLOSED;
            sock_bump(s);
            break;
        }
        if (signal_pending(current)) return -EINTR;
        sleep_on(&s->chan, jiffies + 1, 1);
    }
    if (s->tcp_state == TCP_ESTABLISHED) return 0;
    int e = s->error ? s->error : -ECONNREFUSED;
    s->error = 0;
    return e;
}

int socket_bind_user(struct file *f, u64 uaddr, int alen)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    int err = 0; u16 port = 0;
    u32 ip = sockaddr_ip(uaddr, alen, &port, &err);
    if (err) return err;
    if (port == 0) port = pick_ephemeral_port();
    s->local_port = port;
    if (ip != 0) s->local_ip = ip;
    return 0;
}

int socket_listen_file(struct file *f, int backlog)
{
    (void)backlog;
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    return -EOPNOTSUPP;
}

int socket_accept_user(struct file *f, u64 uaddr, u64 ualenptr, int flags)
{
    (void)uaddr; (void)ualenptr; (void)flags;
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    return -EOPNOTSUPP;
}

int socket_getname_user(struct file *f, u64 uaddr, u64 ulenptr, int peer)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    int ulen = 0;
    if (copy_from_user(&ulen, (const void *)ulenptr, sizeof(int)) < 0) return -EFAULT;
    if (ulen < 0) return -EINVAL;
    if (peer && !s->connected) return -ENOTCONN;
    u8 sa[16];
    memset(sa, 0, sizeof(sa));
    u16 fam = AF_INET;
    memcpy(sa, &fam, 2);
    u16 port = htons16(peer ? s->remote_port : s->local_port);
    memcpy(sa + 2, &port, 2);
    u32 ip = htonl32(peer ? s->remote_ip : s->local_ip);
    memcpy(sa + 4, &ip, 4);
    int cp = ulen < 16 ? ulen : 16;
    if (cp > 0 && copy_to_user((void *)uaddr, sa, (size_t)cp) < 0) return -EFAULT;
    int actual = 16;
    if (copy_to_user((void *)ulenptr, &actual, sizeof(int)) < 0) return -EFAULT;
    return 0;
}

int socket_setsockopt_file(struct file *f, int level, int opt, u64 uval, int len)
{
    (void)opt; (void)uval; (void)len;
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    if (level == SOL_SOCKET || level == 0 || level == 6 || level == 41) return 0;
    return -ENOPROTOOPT;
}

int socket_getsockopt_file(struct file *f, int level, int opt, u64 uval, u64 ulenptr)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    int ulen = 0;
    if (copy_from_user(&ulen, (const void *)ulenptr, sizeof(int)) < 0) return -EFAULT;
    if (ulen < 0) return -EINVAL;
    int value = 0;
    if (level == SOL_SOCKET) {
        if (opt == SO_TYPE) value = s->type;
        else if (opt == SO_DOMAIN) value = s->domain;
        else if (opt == SO_PROTOCOL) value = s->protocol;
        else if (opt == SO_ERROR) { value = -s->error; }
        else if (opt == SO_SNDBUF || opt == SO_RCVBUF) value = 65536;
        else value = 0;
    } else {
        value = 0;
    }
    int n = ulen < (int)sizeof(int) ? ulen : (int)sizeof(int);
    if (n > 0 && copy_to_user((void *)uval, &value, (size_t)n) < 0) return -EFAULT;
    int actual = n;
    if (copy_to_user((void *)ulenptr, &actual, sizeof(int)) < 0) return -EFAULT;
    return 0;
}

int socket_shutdown_file(struct file *f, int how)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    if (s->type == SOCK_DGRAM) return 0;
    if (how == 1 || how == 2) {
        s->shut_wr = 1;
        if (!s->fin_sent && !s->fin_pending &&
            s->tcp_state != TCP_CLOSED && s->tcp_state != TCP_SYN_SENT) {
            s->fin_pending = 1;
            tcp_output(s);
        }
    }
    if (how == 0 || how == 2) s->shut_rd = 1;
    return 0;
}

static ssize_t sock_stream_write_kernel(struct socket *s, const void *buf, size_t len, int nonblock)
{
    if (!s || s->type != SOCK_STREAM) return -ENOTSOCK;
    if (s->shut_wr || s->fin_sent || s->fin_pending) return -EPIPE;
    size_t done = 0;
    while (done < len) {
        net_poll();
        if (s->error) {
            int e = s->error;
            if (done == 0) return e;
            return (ssize_t)done;
        }
        if (s->tcp_state == TCP_CLOSED) return done ? (ssize_t)done : -EPIPE;
        if (s->tcp_state == TCP_SYN_SENT) {
            if (nonblock) return done ? (ssize_t)done : -EAGAIN;
            if (signal_pending(current)) return done ? (ssize_t)done : -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
            continue;
        }
        if (s->tcp_state == TCP_TIME_WAIT) return done ? (ssize_t)done : -EPIPE;
        if (s->shut_wr || s->fin_sent || s->fin_pending) return done ? (ssize_t)done : -EPIPE;
        u32 space = s->send_cap - s->send_len;
        if (space == 0) {
            if (nonblock) return done ? (ssize_t)done : -EAGAIN;
            if (signal_pending(current)) return done ? (ssize_t)done : -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
            continue;
        }
        size_t chunk = len - done;
        if (chunk > space) chunk = space;
        u32 off = ring_index(s->snd_una + s->send_len, s->send_cap);
        u32 first = s->send_cap - off;
        if (first > chunk) first = (u32)chunk;
        memcpy(s->send_buf + off, (const u8 *)buf + done, first);
        if (first < chunk)
            memcpy(s->send_buf, (const u8 *)buf + done + first, chunk - first);
        s->send_len += (u32)chunk;
        done += chunk;
        tcp_output(s);
        if (s->ino) s->ino->poll_seq++;
        if (nonblock) break;
    }
    return (ssize_t)done;
}

static ssize_t sock_stream_read_kernel(struct socket *s, void *buf, size_t len, int nonblock)
{
    if (!s || s->type != SOCK_STREAM) return -ENOTSOCK;
    if (len == 0) return 0;
    for (;;) {
        net_poll();
        if (s->recv_len > 0) {
            size_t n = len < s->recv_len ? len : s->recv_len;
            u32 off = ring_index(s->recv_head, s->recv_cap);
            u32 first = s->recv_cap - off;
            if (first > n) first = (u32)n;
            memcpy(buf, s->recv_buf + off, first);
            if (first < n) memcpy((u8 *)buf + first, s->recv_buf, n - first);
            s->recv_head = (s->recv_head + (u32)n) & (s->recv_cap - 1);
            s->recv_len -= (u32)n;
            u32 newadv = tcp_adv_window(s);
            if (newadv > (u32)s->last_adv_wnd + 2u * (s->peer_mss ? s->peer_mss : 536) ||
                s->last_adv_wnd < 1460) {
                if (s->tcp_state == TCP_ESTABLISHED || s->tcp_state == TCP_FIN_WAIT_1 ||
                    s->tcp_state == TCP_FIN_WAIT_2 || s->tcp_state == TCP_CLOSE_WAIT)
                    tcp_send_ack(s);
            }
            return (ssize_t)n;
        }
        if (s->error) {
            int e = s->error;
            s->error = 0;
            return e;
        }
        if (s->peer_eof || s->tcp_state == TCP_CLOSE_WAIT || s->tcp_state == TCP_TIME_WAIT ||
            s->tcp_state == TCP_LAST_ACK || s->tcp_state == TCP_CLOSED) {
            if (s->tcp_state == TCP_CLOSED && !s->peer_eof && s->connected)
                return -ECONNRESET;
            return 0;
        }
        if (s->tcp_state == TCP_SYN_SENT) {
            if (nonblock) return -EAGAIN;
            if (signal_pending(current)) return -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
            continue;
        }
        if (s->tcp_state == TCP_FIN_WAIT_1 || s->tcp_state == TCP_FIN_WAIT_2 ||
            s->tcp_state == TCP_ESTABLISHED) {
            if (nonblock) return -EAGAIN;
            if (signal_pending(current)) return -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
            continue;
        }
        if (nonblock) return -EAGAIN;
        if (signal_pending(current)) return -EINTR;
        sleep_on(&s->chan, jiffies + 1, 1);
    }
}

static int socket_send_common(struct socket *s, struct file *f, u64 ubuf, size_t len,
                              int flags, u32 dst_ip, u16 dst_port, int has_dst)
{
    if (!s) return -ENOTSOCK;
    int nonblock = (f->flags & O_NONBLOCK) != 0 || (flags & 0x40) != 0;
    if (s->type == SOCK_DGRAM) {
        if (!has_dst) {
            if (!s->connected) return -EDESTADDRREQ;
            dst_ip = s->remote_ip;
            dst_port = s->remote_port;
        }
        if (len > 1472) return -EMSGSIZE;
        u8 tmp[1480];
        if (len > 0 && copy_from_user(tmp, (const void *)ubuf, len) < 0) return -EFAULT;
        net_poll();
        int ur = udp_send_packet(s, dst_ip, dst_port, tmp, (u32)len);
        return ur;
    }
    /* stream: copy from user in chunks through a kernel buffer */
    u8 tmp[4096];
    size_t done = 0;
    while (done < len) {
        size_t chunk = len - done;
        if (chunk > sizeof(tmp)) chunk = sizeof(tmp);
        if (copy_from_user(tmp, (const void *)(ubuf + done), chunk) < 0)
            return done ? (int)done : -EFAULT;
        ssize_t r = sock_stream_write_kernel(s, tmp, chunk, nonblock);
        if (r < 0) return done ? (int)done : (int)r;
        done += (size_t)r;
        if ((size_t)r < chunk) break;
    }
    return (int)done;
}

static int socket_recv_common(struct socket *s, struct file *f, u64 ubuf, size_t len,
                              int flags, u64 uaddr, u64 ualenptr, int want_addr)
{
    if (!s) return -ENOTSOCK;
    int nonblock = (f->flags & O_NONBLOCK) != 0 || (flags & 0x40) != 0;
    int peek = (flags & 0x2) != 0;
    if (len == 0) return 0;
    if (s->type == SOCK_DGRAM) {
        for (;;) {
            net_poll();
            if (s->shut_rd) return 0;
            if (s->dg_count > 0) {
                struct dgram *dg = &s->dgrams[s->dg_head];
                size_t n = len < dg->len ? len : dg->len;
                if (n > 0 && copy_to_user((void *)ubuf, dg->data, n) < 0) return -EFAULT;
                if (!peek) {
                    s->dg_head = (s->dg_head + 1) % DG_CAP;
                    s->dg_count--;
                    if (s->ino) s->ino->poll_seq++;
                }
                if (want_addr && uaddr && ualenptr) {
                    int ulen = 0;
                    copy_from_user(&ulen, (const void *)ualenptr, sizeof(int));
                    u8 sa[16];
                    memset(sa, 0, sizeof(sa));
                    u16 fam = AF_INET;
                    memcpy(sa, &fam, 2);
                    u16 port = htons16(dg->from_port);
                    memcpy(sa + 2, &port, 2);
                    u32 ip = htonl32(dg->from_ip);
                    memcpy(sa + 4, &ip, 4);
                    int cp = ulen < 16 ? ulen : 16;
                    if (cp > 0) copy_to_user((void *)uaddr, sa, (size_t)cp);
                    int actual = 16;
                    copy_to_user((void *)ualenptr, &actual, sizeof(int));
                }
                return (int)n;
            }
            if (nonblock) return -EAGAIN;
            if (signal_pending(current)) return -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
        }
    }
    /* stream */
    if (want_addr && uaddr && ualenptr) {
        int actual = 0;
        copy_to_user((void *)ualenptr, &actual, sizeof(int));
    }
    for (;;) {
        net_poll();
        if (s->recv_len > 0) {
            size_t n = len < s->recv_len ? len : s->recv_len;
            u32 off = ring_index(s->recv_head, s->recv_cap);
            u32 first = s->recv_cap - off;
            if (first > n) first = (u32)n;
            u8 tmp[4096];
            size_t copy = n;
            size_t done = 0;
            while (done < copy) {
                size_t chunk = copy - done;
                if (chunk > sizeof(tmp)) chunk = sizeof(tmp);
                u32 o = ring_index(s->recv_head + (u32)done, s->recv_cap);
                u32 fst = s->recv_cap - o;
                if (fst > chunk) fst = (u32)chunk;
                memcpy(tmp, s->recv_buf + o, fst);
                if (fst < chunk) memcpy(tmp + fst, s->recv_buf, chunk - fst);
                if (copy_to_user((void *)(ubuf + done), tmp, chunk) < 0) return -EFAULT;
                done += chunk;
            }
            (void)first;
            if (!peek) {
                s->recv_head = (s->recv_head + (u32)n) & (s->recv_cap - 1);
                s->recv_len -= (u32)n;
                u32 newadv = tcp_adv_window(s);
                if (newadv > (u32)s->last_adv_wnd + 2u * (s->peer_mss ? s->peer_mss : 536) ||
                    s->last_adv_wnd < 1460) {
                    if (s->tcp_state == TCP_ESTABLISHED || s->tcp_state == TCP_FIN_WAIT_1 ||
                        s->tcp_state == TCP_FIN_WAIT_2 || s->tcp_state == TCP_CLOSE_WAIT)
                        tcp_send_ack(s);
                }
            }
            return (int)n;
        }
        if (s->error) { int e = s->error; s->error = 0; return e; }
        if (s->peer_eof || s->tcp_state == TCP_CLOSE_WAIT || s->tcp_state == TCP_TIME_WAIT ||
            s->tcp_state == TCP_LAST_ACK || s->tcp_state == TCP_CLOSED) {
            if (s->tcp_state == TCP_CLOSED && !s->peer_eof && s->connected)
                return -ECONNRESET;
            return 0;
        }
        if (s->tcp_state == TCP_SYN_SENT ||
            s->tcp_state == TCP_ESTABLISHED ||
            s->tcp_state == TCP_FIN_WAIT_1 ||
            s->tcp_state == TCP_FIN_WAIT_2) {
            if (nonblock) return -EAGAIN;
            if (signal_pending(current)) return -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
            continue;
        }
        if (nonblock) return -EAGAIN;
        if (signal_pending(current)) return -EINTR;
        sleep_on(&s->chan, jiffies + 1, 1);
    }
}

int socket_sendto_user(struct file *f, u64 ubuf, size_t len, int flags,
                       u64 uaddr, int alen)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    u32 ip = 0; u16 port = 0; int has_dst = 0;
    if (uaddr && alen > 0) {
        int err = 0;
        ip = sockaddr_ip(uaddr, alen, &port, &err);
        if (err) return err;
        has_dst = 1;
    }
    return socket_send_common(s, f, ubuf, len, flags, ip, port, has_dst);
}

int socket_recvfrom_user(struct file *f, u64 ubuf, size_t len, int flags,
                         u64 uaddr, u64 ualenptr)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    return socket_recv_common(s, f, ubuf, len, flags, uaddr, ualenptr, uaddr != 0);
}

struct k_msghdr {
    u64 msg_name;
    u32 msg_namelen;
    u32 pad;
    u64 msg_iov;
    u64 msg_iovlen;
    u64 msg_control;
    u64 msg_controllen;
    int msg_flags;
    int pad2;
};
struct k_iovec { u64 base; u64 len; };

int socket_sendmsg_user(struct file *f, u64 umsg, int flags)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    struct k_msghdr mh;
    if (copy_from_user(&mh, (const void *)umsg, sizeof(mh)) < 0) return -EFAULT;
    u32 ip = 0; u16 port = 0; int has_dst = 0;
    if (mh.msg_name && mh.msg_namelen > 0) {
        int err = 0;
        ip = sockaddr_ip(mh.msg_name, (int)mh.msg_namelen, &port, &err);
        if (err) return err;
        has_dst = 1;
    }
    if (mh.msg_iovlen > 64) return -EINVAL;
    if (s->type == SOCK_DGRAM) {
        u8 tmp[1480];
        size_t total = 0;
        for (u64 i = 0; i < mh.msg_iovlen; i++) {
            struct k_iovec iov;
            if (copy_from_user(&iov, (const void *)(mh.msg_iov + i * sizeof(iov)), sizeof(iov)) < 0)
                return -EFAULT;
            if (total + iov.len > 1472) return -EMSGSIZE;
            if (iov.len && copy_from_user(tmp + total, (const void *)iov.base, (size_t)iov.len) < 0)
                return -EFAULT;
            total += (size_t)iov.len;
        }
        if (!has_dst) {
            if (!s->connected) return -EDESTADDRREQ;
            ip = s->remote_ip; port = s->remote_port;
        }
        net_poll();
        int ur = udp_send_packet(s, ip, port, tmp, (u32)total);
        return ur;
    }
    int total = 0;
    for (u64 i = 0; i < mh.msg_iovlen; i++) {
        struct k_iovec iov;
        if (copy_from_user(&iov, (const void *)(mh.msg_iov + i * sizeof(iov)), sizeof(iov)) < 0)
            return total ? total : -EFAULT;
        int r = socket_send_common(s, f, iov.base, (size_t)iov.len, flags, ip, port, has_dst);
        if (r < 0) return total ? total : r;
        total += r;
        if ((u64)r < iov.len) break;
    }
    return total;
}

int socket_recvmsg_user(struct file *f, u64 umsg, int flags)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    struct k_msghdr mh;
    if (copy_from_user(&mh, (const void *)umsg, sizeof(mh)) < 0) return -EFAULT;
    if (mh.msg_iovlen > 64) return -EINVAL;
    int nonblock = (f->flags & O_NONBLOCK) != 0 || (flags & 0x40) != 0;
    int peek = (flags & 0x2) != 0;
    if (s->type == SOCK_DGRAM) {
        for (;;) {
            net_poll();
            if (s->dg_count > 0) {
                struct dgram *dg = &s->dgrams[s->dg_head];
                size_t dglen = dg->len;
                size_t copied = 0;
                for (u64 i = 0; i < mh.msg_iovlen && copied < dglen; i++) {
                    struct k_iovec iov;
                    if (copy_from_user(&iov, (const void *)(mh.msg_iov + i * sizeof(iov)), sizeof(iov)) < 0)
                        return -EFAULT;
                    if (iov.len == 0) continue;
                    size_t chunk = dglen - copied;
                    if (chunk > iov.len) chunk = (size_t)iov.len;
                    if (copy_to_user((void *)iov.base, dg->data + copied, chunk) < 0) return -EFAULT;
                    copied += chunk;
                }
                if (mh.msg_name && mh.msg_namelen > 0) {
                    u8 sa[16];
                    memset(sa, 0, sizeof(sa));
                    u16 fam = AF_INET;
                    memcpy(sa, &fam, 2);
                    u16 port = htons16(dg->from_port);
                    memcpy(sa + 2, &port, 2);
                    u32 ip = htonl32(dg->from_ip);
                    memcpy(sa + 4, &ip, 4);
                    int cp = mh.msg_namelen < 16 ? (int)mh.msg_namelen : 16;
                    if (copy_to_user((void *)mh.msg_name, sa, (size_t)cp) < 0) return -EFAULT;
                    mh.msg_namelen = 16;
                }
                mh.msg_flags = 0;
                if (!peek) {
                    s->dg_head = (s->dg_head + 1) % DG_CAP;
                    s->dg_count--;
                    if (s->ino) s->ino->poll_seq++;
                }
                if (copy_to_user((void *)umsg, &mh, sizeof(mh)) < 0) return -EFAULT;
                return (int)copied;
            }
            if (nonblock) return -EAGAIN;
            if (signal_pending(current)) return -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
        }
    }
    int total = 0;
    for (u64 i = 0; i < mh.msg_iovlen; i++) {
        struct k_iovec iov;
        if (copy_from_user(&iov, (const void *)(mh.msg_iov + i * sizeof(iov)), sizeof(iov)) < 0)
            return total ? total : -EFAULT;
        if (iov.len == 0) continue;
        int r = socket_recv_common(s, f, iov.base, (size_t)iov.len, flags, 0, 0, 0);
        if (r < 0) return total ? total : r;
        total += r;
        if ((u64)r < iov.len || r == 0) break;
    }
    mh.msg_flags = 0;
    if (mh.msg_name) mh.msg_namelen = 0;
    if (copy_to_user((void *)umsg, &mh, sizeof(mh)) < 0) return -EFAULT;
    return total;
}

ssize_t socket_read_file(struct file *f, void *buf, size_t count)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    int nonblock = (f->flags & O_NONBLOCK) != 0;
    if (s->type == SOCK_DGRAM) {
        for (;;) {
            net_poll();
            if (s->dg_count > 0) {
                struct dgram *dg = &s->dgrams[s->dg_head];
                size_t n = count < dg->len ? count : dg->len;
                if (n) memcpy(buf, dg->data, n);
                s->dg_head = (s->dg_head + 1) % DG_CAP;
                s->dg_count--;
                if (s->ino) s->ino->poll_seq++;
                return (ssize_t)n;
            }
            if (nonblock) return -EAGAIN;
            if (signal_pending(current)) return -EINTR;
            sleep_on(&s->chan, jiffies + 1, 1);
        }
    }
    ssize_t r = sock_stream_read_kernel(s, buf, count, nonblock);
    return r;
}

ssize_t socket_write_file(struct file *f, const void *buf, size_t count)
{
    struct socket *s = sock_of(f);
    if (!s) return -ENOTSOCK;
    int nonblock = (f->flags & O_NONBLOCK) != 0;
    if (s->type == SOCK_DGRAM) {
        if (!s->connected) return -EDESTADDRREQ;
        net_poll();
        return udp_send_packet(s, s->remote_ip, s->remote_port, (const u8 *)buf, (u32)count);
    }
    return sock_stream_write_kernel(s, buf, count, nonblock);
}

short socket_poll(struct inode *ino)
{
    struct socket *s = ino ? (struct socket *)ino->priv : NULL;
    if (!s) return POLLERR;
    short ev = 0;
    if (s->type == SOCK_DGRAM) {
        if (s->dg_count > 0 && !s->shut_rd) ev |= POLLIN | POLLRDNORM;
        ev |= POLLOUT | POLLWRNORM;
        return ev;
    }
    if (s->error) {
        ev |= POLLOUT | POLLERR | POLLHUP;
        return ev;
    }
    if (s->tcp_state == TCP_SYN_SENT) {
        return 0;
    }
    if (s->tcp_state == TCP_ESTABLISHED || s->tcp_state == TCP_CLOSE_WAIT ||
        s->tcp_state == TCP_FIN_WAIT_1 || s->tcp_state == TCP_FIN_WAIT_2) {
        if ((s->recv_len > 0 || s->peer_eof) && !s->shut_rd) ev |= POLLIN | POLLRDNORM;
        if (s->send_len < s->send_cap && !s->shut_wr && !s->fin_sent && !s->fin_pending)
            ev |= POLLOUT | POLLWRNORM;
        return ev;
    }
    if (s->tcp_state == TCP_CLOSED) {
        if (s->peer_eof || !s->connected) ev |= POLLIN | POLLHUP;
        else ev |= POLLHUP | POLLERR;
        return ev;
    }
    if (s->tcp_state == TCP_TIME_WAIT || s->tcp_state == TCP_LAST_ACK ||
        s->tcp_state == TCP_CLOSING) {
        ev |= POLLIN | POLLHUP;
        return ev;
    }
    return ev;
}

/* ---------------- timers / poll ---------------- */
static void net_timers(void)
{
    u64 now = jiffies;
    for (struct socket *s = sock_list; s; s = s->next) {
        if (s->type != SOCK_STREAM) continue;
        if (s->tcp_state == TCP_SYN_SENT) {
            if (now - s->last_tx_tick >= 50) {
                s->syn_retries++;
                if (s->syn_retries > 20) {
                    s->error = -ETIMEDOUT;
                    s->tcp_state = TCP_CLOSED;
                    sock_bump(s);
                    continue;
                }
                s->last_tx_tick = now;
                tcp_send_raw(s, s->iss, TCP_SYN, 0, NULL, 0, 1);
            }
        } else if (s->tcp_state == TCP_ESTABLISHED || s->tcp_state == TCP_CLOSE_WAIT ||
                   s->tcp_state == TCP_FIN_WAIT_1 || s->tcp_state == TCP_FIN_WAIT_2 ||
                   s->tcp_state == TCP_LAST_ACK) {
            if (now - s->last_tx_tick < 50) continue;
            if (s->send_len > 0) {
                u32 sent_bytes = s->snd_nxt > s->snd_una ? s->snd_nxt - s->snd_una : 0;
                if (sent_bytes > s->send_len) sent_bytes = s->send_len;
                if (sent_bytes > 0) {
                    u16 mss = s->peer_mss ? s->peer_mss : 536;
                    if (mss > 1460) mss = 1460;
                    u32 chunk = sent_bytes > mss ? mss : sent_bytes;
                    u8 tmp[1460];
                    u32 off = ring_index(s->snd_una, s->send_cap);
                    u32 first = s->send_cap - off;
                    if (first > chunk) first = chunk;
                    memcpy(tmp, s->send_buf + off, first);
                    if (first < chunk) memcpy(tmp + first, s->send_buf, chunk - first);
                    tcp_send_raw(s, s->snd_una, TCP_ACK | TCP_PSH, s->rcv_nxt, tmp, chunk, 0);
                    s->last_tx_tick = now;
                }
            } else if (s->fin_sent && !s->fin_acked) {
                tcp_send_raw(s, s->fin_seq, TCP_FIN | TCP_ACK, s->rcv_nxt, NULL, 0, 0);
                s->last_tx_tick = now;
            }
        }
    }
}

static void e1000_poll_rx(void)
{
    if (!e1000_present) return;
    for (int n = 0; n < E1000_RING; n++) {
        struct e1000_rx_desc *d = &e1000_rx_ring[e1000_rx_cur];
        if (!(d->status & 1u)) break;
        u8 status = d->status;
        u16 len = d->length;
        if ((status & 2u) && len >= ETH_HLEN && len <= E1000_BUF_SIZE) {
            eth_input((const u8 *)phys_to_virt(d->addr), len);
        }
        d->status = 0;
        d->errors = 0;
        d->length = 0;
        asm volatile("" ::: "memory");
        e1000_write(E1000_REG_RDT, e1000_rx_cur);
        e1000_rx_cur = (e1000_rx_cur + 1) % E1000_RING;
    }
}

void net_poll(void)
{
    if (!e1000_present) return;
    u64 flags = irq_save();
    e1000_poll_rx();
    net_timers();
    irq_restore(flags);
}

void net_init(void)
{
    memset(arp_cache, 0, sizeof(arp_cache));
    memset(arp_pending, 0, sizeof(arp_pending));
    if (e1000_init() == 0) {
        kprintf("[net] ip=%u.%u.%u.%u gw=%u.%u.%u.%u dns=%u.%u.%u.%u\n",
                (NET_IP >> 24) & 255, (NET_IP >> 16) & 255, (NET_IP >> 8) & 255, NET_IP & 255,
                (NET_GATEWAY >> 24) & 255, (NET_GATEWAY >> 16) & 255,
                (NET_GATEWAY >> 8) & 255, NET_GATEWAY & 255,
                (NET_DNS >> 24) & 255, (NET_DNS >> 16) & 255,
                (NET_DNS >> 8) & 255, NET_DNS & 255);
    } else {
        kprintf("[net] no e1000 NIC found\n");
    }
}
