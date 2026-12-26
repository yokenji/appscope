// SPDX-License-Identifier: GPL-2.0
// Counts network payload per process and socket, and the final disk totals of
// exiting processes. Only reads kernel state.
#include "vmlinux.h"
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_endian.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

char LICENSE[] SEC("license") = "GPL";

#define AF_INET 2
#define AF_INET6 10
#define PROTO_TCP 6
#define PROTO_UDP 17

struct flow_key {
	__u64 cgroup;
	__u32 tgid;
	__u16 lport; // host byte order
	__u16 rport; // host byte order
	__u8 raddr[16]; // IPv4 is stored as ::ffff:a.b.c.d
	__u8 proto;
	__u8 pad[7];
};

struct flow_value {
	__u64 tx;
	__u64 rx;
	char comm[16];
	// Latest state of the socket.
	__u8 laddr[16];
	__u32 ifindex; // of received packets; 0 when unknown
	__u32 rtt_us;
	__u32 resent;
	__u32 pad;
};

struct exit_value {
	__u64 read_bytes;
	__u64 write_bytes;
	__u64 cgroup;
	char comm[16];
};

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 65536);
	__type(key, struct flow_key);
	__type(value, struct flow_value);
} flows SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 16384);
	__type(key, __u32);
	__type(value, struct exit_value);
} exits SEC(".maps");

// Bytes that could not be attributed because a map was full: 0 = net, 1 = disk.
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 2);
	__type(key, __u32);
	__type(value, __u64);
} missed SEC(".maps");

static __always_inline void add_missed(__u32 idx, __u64 bytes)
{
	__u64 *m = bpf_map_lookup_elem(&missed, &idx);
	if (m)
		__sync_fetch_and_add(m, bytes);
}

static __always_inline void set_v4(struct flow_key *k, __be32 addr)
{
	k->raddr[10] = 0xff;
	k->raddr[11] = 0xff;
	__builtin_memcpy(&k->raddr[12], &addr, 4);
}

static __always_inline void init_key(struct flow_key *k, struct sock *sk, __u8 proto)
{
	__builtin_memset(k, 0, sizeof(*k));
	k->cgroup = bpf_get_current_cgroup_id();
	k->tgid = bpf_get_current_pid_tgid() >> 32;
	k->proto = proto;
	k->lport = BPF_CORE_READ(sk, __sk_common.skc_num);
	k->rport = bpf_ntohs(BPF_CORE_READ(sk, __sk_common.skc_dport));
	if (BPF_CORE_READ(sk, __sk_common.skc_family) == AF_INET6)
		BPF_CORE_READ_INTO(&k->raddr, sk, __sk_common.skc_v6_daddr);
	else
		set_v4(k, BPF_CORE_READ(sk, __sk_common.skc_daddr));
}

static __always_inline void describe(struct flow_value *v, struct flow_key *k, struct sock *sk,
				     __u32 ifindex)
{
	if (BPF_CORE_READ(sk, __sk_common.skc_family) == AF_INET6) {
		BPF_CORE_READ_INTO(&v->laddr, sk, __sk_common.skc_v6_rcv_saddr);
	} else {
		__be32 addr = BPF_CORE_READ(sk, __sk_common.skc_rcv_saddr);
		v->laddr[10] = 0xff;
		v->laddr[11] = 0xff;
		__builtin_memcpy(&v->laddr[12], &addr, 4);
	}
	if (k->proto == PROTO_TCP) {
		struct tcp_sock *tp = (struct tcp_sock *)sk;
		v->rtt_us = BPF_CORE_READ(tp, srtt_us) >> 3;
		v->resent = BPF_CORE_READ(tp, total_retrans);
		ifindex = BPF_CORE_READ(sk, sk_rx_dst_ifindex);
	}
	if (!ifindex)
		ifindex = BPF_CORE_READ(sk, __sk_common.skc_bound_dev_if);
	if (ifindex)
		v->ifindex = ifindex;
}

static __always_inline void account(struct flow_key *k, struct sock *sk, __u32 ifindex, __u64 tx,
				    __u64 rx)
{
	struct flow_value *v = bpf_map_lookup_elem(&flows, k);
	if (!v) {
		struct flow_value fresh = {};
		bpf_get_current_comm(fresh.comm, sizeof(fresh.comm));
		// NOEXIST: another CPU may have created it in the meantime.
		bpf_map_update_elem(&flows, k, &fresh, BPF_NOEXIST);
		v = bpf_map_lookup_elem(&flows, k);
		if (!v) {
			add_missed(0, tx + rx);
			return;
		}
	}
	describe(v, k, sk, ifindex);
	if (tx)
		__sync_fetch_and_add(&v->tx, tx);
	if (rx)
		__sync_fetch_and_add(&v->rx, rx);
}

SEC("fexit/tcp_sendmsg")
int BPF_PROG(on_tcp_send, struct sock *sk, struct msghdr *msg, size_t size, int ret)
{
	struct flow_key k;
	if (ret <= 0)
		return 0;
	init_key(&k, sk, PROTO_TCP);
	account(&k, sk, 0, ret, 0);
	return 0;
}

SEC("fentry/tcp_cleanup_rbuf")
int BPF_PROG(on_tcp_recv, struct sock *sk, int copied)
{
	struct flow_key k;
	if (copied <= 0)
		return 0;
	init_key(&k, sk, PROTO_TCP);
	account(&k, sk, 0, 0, copied);
	return 0;
}

// Unconnected UDP sockets carry the destination in the message, not the socket.
SEC("fexit/udp_sendmsg")
int BPF_PROG(on_udp_send, struct sock *sk, struct msghdr *msg, size_t len, int ret)
{
	struct flow_key k;
	struct sockaddr_in *name;
	if (ret <= 0)
		return 0;
	init_key(&k, sk, PROTO_UDP);
	name = BPF_CORE_READ(msg, msg_name);
	if (name) {
		// udpv6_sendmsg hands v4-mapped sends over with a rewritten AF_INET name.
		__builtin_memset(k.raddr, 0, sizeof(k.raddr));
		set_v4(&k, BPF_CORE_READ(name, sin_addr.s_addr));
		k.rport = bpf_ntohs(BPF_CORE_READ(name, sin_port));
	}
	account(&k, sk, 0, ret, 0);
	return 0;
}

static __always_inline bool is_v4_mapped(const __u8 *a)
{
	__u32 w[3];
	__builtin_memcpy(w, a, sizeof(w));
	return w[0] == 0 && w[1] == 0 && w[2] == bpf_htonl(0xffff);
}

SEC("fexit/udpv6_sendmsg")
int BPF_PROG(on_udp6_send, struct sock *sk, struct msghdr *msg, size_t len, int ret)
{
	struct flow_key k;
	struct sockaddr_in6 *name;
	if (ret <= 0)
		return 0;
	init_key(&k, sk, PROTO_UDP);
	name = BPF_CORE_READ(msg, msg_name);
	if (name) {
		// An AF_INET name was passed on to udp_sendmsg, which counted it.
		if (BPF_CORE_READ(name, sin6_family) != AF_INET6)
			return 0;
		BPF_CORE_READ_INTO(&k.raddr, name, sin6_addr);
		k.rport = bpf_ntohs(BPF_CORE_READ(name, sin6_port));
	}
	if (is_v4_mapped(k.raddr))
		return 0;
	account(&k, sk, 0, ret, 0);
	return 0;
}

SEC("fentry/skb_consume_udp")
int BPF_PROG(on_udp_recv, struct sock *sk, struct sk_buff *skb, int len)
{
	struct flow_key k;
	unsigned char *head;
	struct udphdr uh;
	__u8 version = 0;
	if (len <= 0) // negative when the caller only peeked
		return 0;
	init_key(&k, sk, PROTO_UDP);
	head = BPF_CORE_READ(skb, head);
	if (!bpf_probe_read_kernel(&uh, sizeof(uh), head + BPF_CORE_READ(skb, transport_header)))
		k.rport = bpf_ntohs(uh.source);
	head += BPF_CORE_READ(skb, network_header);
	bpf_probe_read_kernel(&version, 1, head);
	if (version >> 4 == 6) {
		bpf_probe_read_kernel(k.raddr, 16, head + offsetof(struct ipv6hdr, saddr));
	} else if (version >> 4 == 4) {
		__be32 saddr = 0;
		bpf_probe_read_kernel(&saddr, 4, head + offsetof(struct iphdr, saddr));
		__builtin_memset(k.raddr, 0, sizeof(k.raddr));
		set_v4(&k, saddr);
	}
	account(&k, sk, BPF_CORE_READ(skb, skb_iif), 0, len);
	return 0;
}

// Runs for every exiting thread; the sum per tgid is the process total.
SEC("tp_btf/sched_process_exit")
int BPF_PROG(on_exit, struct task_struct *task)
{
	__u32 tgid = BPF_CORE_READ(task, tgid);
	__u64 rd = BPF_CORE_READ(task, ioac.read_bytes);
	__u64 wr = BPF_CORE_READ(task, ioac.write_bytes);
	struct exit_value *v;
	if (!rd && !wr)
		return 0;
	v = bpf_map_lookup_elem(&exits, &tgid);
	if (!v) {
		struct exit_value fresh = {};
		fresh.cgroup = bpf_get_current_cgroup_id();
		bpf_get_current_comm(fresh.comm, sizeof(fresh.comm));
		bpf_map_update_elem(&exits, &tgid, &fresh, BPF_NOEXIST);
		v = bpf_map_lookup_elem(&exits, &tgid);
		if (!v) {
			add_missed(1, rd + wr);
			return 0;
		}
	}
	__sync_fetch_and_add(&v->read_bytes, rd);
	__sync_fetch_and_add(&v->write_bytes, wr);
	return 0;
}
