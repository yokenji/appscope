// SPDX-License-Identifier: GPL-2.0
// Counts opens, reads and writes per file for the watched app. Attached only while the user looks
// at the files of an app.
#include "vmlinux.h"
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

char LICENSE[] SEC("license") = "GPL";

#define S_IFMT 00170000
#define S_IFREG 0100000
#define PARTS 16
#define PART_LEN 96
#define WATCH_CGROUP (1ULL << 63)

struct file_key {
	__u64 ino;
	__u32 dev;
	__u32 tgid;
};

struct file_value {
	__u64 read;
	__u64 written;
	__u64 opens;
	__u64 reads;
	__u64 writes;
	__u32 parts; // number of names, last path component first
	__u32 complete; // the walk reached the root
	// 3 * 32 is PART_LEN; split because the Rust generator needs arrays of 32 or less.
	char names[PARTS][3][32];
};

// Process IDs, and cgroup IDs marked with WATCH_CGROUP.
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 8192);
	__type(key, __u64);
	__type(value, __u8);
} watch SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_LRU_HASH);
	__uint(max_entries, 4096);
	__type(key, struct file_key);
	__type(value, struct file_value);
} files SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, __u32);
	__type(value, struct file_value);
} scratch SEC(".maps");

static __always_inline void walk(struct file_value *v, struct file *file)
{
	struct dentry *d = BPF_CORE_READ(file, f_path.dentry);
	struct mount *m = container_of(BPF_CORE_READ(file, f_path.mnt), struct mount, mnt);
	__u32 n = 0;

	v->complete = 0;
	for (int i = 0; i < PARTS + 8; i++) {
		struct dentry *parent;
		if (d == BPF_CORE_READ(m, mnt.mnt_root)) {
			struct mount *up = BPF_CORE_READ(m, mnt_parent);
			if (up == m) {
				v->complete = 1;
				break;
			}
			d = BPF_CORE_READ(m, mnt_mountpoint);
			m = up;
			continue;
		}
		parent = BPF_CORE_READ(d, d_parent);
		if (parent == d || n >= PARTS)
			break;
		bpf_probe_read_kernel_str((char *)v->names[n & (PARTS - 1)], PART_LEN,
					  BPF_CORE_READ(d, d_name.name));
		n++;
		d = parent;
	}
	v->parts = n;
}

enum what { OPEN, READ, WRITE };

static __always_inline int count(struct file *file, __s64 ret, enum what what)
{
	__u64 pid = bpf_get_current_pid_tgid() >> 32;
	__u64 cgroup = bpf_get_current_cgroup_id() | WATCH_CGROUP;
	struct file_key key = {};
	struct file_value *v;
	struct inode *inode;
	__u32 zero = 0;

	if (ret < 0 || (ret == 0 && what != OPEN))
		return 0;
	if (!bpf_map_lookup_elem(&watch, &pid) && !bpf_map_lookup_elem(&watch, &cgroup))
		return 0;
	inode = BPF_CORE_READ(file, f_inode);
	if ((BPF_CORE_READ(inode, i_mode) & S_IFMT) != S_IFREG)
		return 0;
	key.ino = BPF_CORE_READ(inode, i_ino);
	key.dev = BPF_CORE_READ(inode, i_sb, s_dev);
	key.tgid = pid;
	v = bpf_map_lookup_elem(&files, &key);
	if (!v) {
		struct file_value *fresh = bpf_map_lookup_elem(&scratch, &zero);
		if (!fresh)
			return 0;
		fresh->read = 0;
		fresh->written = 0;
		fresh->opens = 0;
		fresh->reads = 0;
		fresh->writes = 0;
		walk(fresh, file);
		bpf_map_update_elem(&files, &key, fresh, BPF_NOEXIST);
		v = bpf_map_lookup_elem(&files, &key);
		if (!v)
			return 0;
	}
	if (what == OPEN) {
		__sync_fetch_and_add(&v->opens, 1);
	} else if (what == READ) {
		__sync_fetch_and_add(&v->reads, 1);
		__sync_fetch_and_add(&v->read, ret);
	} else {
		__sync_fetch_and_add(&v->writes, 1);
		__sync_fetch_and_add(&v->written, ret);
	}
	return 0;
}

SEC("fexit/vfs_open")
int BPF_PROG(on_open, const struct path *path, struct file *file, int ret)
{
	return count(file, ret, OPEN);
}

SEC("fexit/vfs_read")
int BPF_PROG(on_read, struct file *file, char *buf, size_t len, loff_t *pos, ssize_t ret)
{
	return count(file, ret, READ);
}

SEC("fexit/vfs_write")
int BPF_PROG(on_write, struct file *file, const char *buf, size_t len, loff_t *pos, ssize_t ret)
{
	return count(file, ret, WRITE);
}

SEC("fexit/vfs_readv")
int BPF_PROG(on_readv, struct file *file, const struct iovec *vec, unsigned long vlen,
	     loff_t *pos, rwf_t flags, ssize_t ret)
{
	return count(file, ret, READ);
}

SEC("fexit/vfs_writev")
int BPF_PROG(on_writev, struct file *file, const struct iovec *vec, unsigned long vlen,
	     loff_t *pos, rwf_t flags, ssize_t ret)
{
	return count(file, ret, WRITE);
}
