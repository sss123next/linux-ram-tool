//! tmpfs/shmem/memfd и SysV shm.
//!
//! По `Documentation/filesystems/tmpfs.rst` ядро всегда держит внутренний tmpfs-маунт
//! (SYSV shm + shared anonymous mappings), которого нет в `/proc/mounts`. Поэтому обход
//! маунтов принципиально недостаточен: SysV берётся из `/proc/sysvipc/shm`.

use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct TmpfsMount {
    pub mountpoint: String,
    pub used_kb: u64,
    pub total_kb: u64,
}

/// Разбор `/proc/mounts`: только tmpfs-семейство.
pub fn parse_mounts(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let _dev = f.next();
        let (Some(mp), Some(fstype)) = (f.next(), f.next()) else {
            continue;
        };
        if fstype == "tmpfs" || fstype == "ramfs" {
            out.push((mp.to_string(), fstype.to_string()));
        }
    }
    out
}

#[derive(Debug, Serialize)]
pub struct SysvSegment {
    pub shmid: u64,
    /// Ядро печатает ключ как `%10d`: `IPC_PRIVATE` и ключи со старшим битом
    /// приходят **отрицательными**. `u64` тут молча терял бы сегменты.
    pub key: i64,
    /// Выделено (`shm_segsz`), а не занято — см. `resident_bytes`.
    pub size_bytes: u64,
    pub nattch: u64,
    pub creator_pid: u64,
    pub last_attach_pid: u64,
    /// Колонки `rss`/`swap` — в **страницах**. Сегмент в 1 GiB с тремя
    /// тронутыми страницами держит 12 KiB RAM, а не гигабайт.
    pub rss_pages: u64,
    pub swap_pages: u64,
}

impl SysvSegment {
    pub fn resident_bytes(&self, page_bytes: u64) -> u64 {
        self.rss_pages.saturating_mul(page_bytes)
    }
    pub fn swapped_bytes(&self, page_bytes: u64) -> u64 {
        self.swap_pages.saturating_mul(page_bytes)
    }
}

/// Разбор `/proc/sysvipc/shm` по формату `sysvipc_shm_proc_show` (`ipc/shm.c`):
/// key shmid perms size cpid lpid nattch uid gid cuid cgid atime dtime ctime rss swap.
/// Заголовок пропускаем; `perms` (`%4o`) нам не нужен.
pub fn parse_sysvipc_shm(text: &str) -> Vec<SysvSegment> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 7 {
            continue;
        }
        let (Ok(key), Ok(shmid), Ok(size_bytes), Ok(cpid), Ok(lpid), Ok(nattch)) = (
            f[0].parse::<i64>(),
            f[1].parse::<u64>(),
            f[3].parse::<u64>(),
            f[4].parse::<u64>(),
            f[5].parse::<u64>(),
            f[6].parse::<u64>(),
        ) else {
            continue;
        };
        out.push(SysvSegment {
            shmid,
            key,
            size_bytes,
            nattch,
            creator_pid: cpid,
            last_attach_pid: lpid,
            rss_pages: f.get(14).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
            swap_pages: f.get(15).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        });
    }
    out
}

/// Размер страницы системы: колонки `rss`/`swap` в `/proc/sysvipc/shm` измерены в страницах.
pub fn page_size_kb() -> u64 {
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        (n as u64) / 1024
    } else {
        4
    }
}

/// Держатели shm/memfd по тексту `/proc/<pid>/maps`: возвращает пути сегментов.
/// Пути удалённых файлов приходят как `/dev/shm/x (deleted)` — скобка снимается,
/// сам факт сохраняется в флаге `deleted`.
pub fn shm_holders(maps_text: &str, pid: u32) -> Vec<(String, bool, u32)> {
    let mut out = Vec::new();
    for line in maps_text.lines() {
        let mut f = line.split_whitespace();
        let _range = f.next();
        let _perm = f.next();
        let _off = f.next();
        let _dev = f.next();
        let _ino = f.next();
        let Some(path) = f.next() else { continue };
        if !(path.starts_with("/dev/shm/")
            || path.starts_with("/memfd:")
            || path.starts_with("/SYSV"))
        {
            continue;
        }
        let deleted = line.trim_end().ends_with(" (deleted)");
        let clean = path.trim_end_matches(" (deleted)").to_string();
        out.push((clean, deleted, pid));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mounts_filters_tmpfs_only() {
        let m = parse_mounts(
            "proc /proc proc rw 0 0\ntmpfs /dev/shm tmpfs rw,nosuid 0 0\nsysfs /sys sysfs ro 0 0\n",
        );
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, "/dev/shm");
    }

    /// Строка собрана по реальному формату `sysvipc_shm_proc_show`:
    /// `%10d %10d %4o %21lu %5u %5u %5lu ... 3×%10llu %21lu %21lu`.
    #[test]
    fn test_parse_sysvipc_shm_skips_header_and_short_lines() {
        let t = "       key      shmid perms                  size  cpid  lpid nattch\n\
                    439041    65536  0644              268435456  1234  5678      2          0     0     0     0          0          0          0                     3                     1\n\
                 обрезок\n";
        let s = parse_sysvipc_shm(t);
        assert_eq!(
            s.len(),
            1,
            "некорректная строка не должна плодить мусорных сегментов"
        );
        assert_eq!(s[0].shmid, 65_536);
        assert_eq!(s[0].size_bytes, 268_435_456);
        assert_eq!(s[0].nattch, 2);
        assert_eq!(s[0].creator_pid, 1234);
        assert_eq!(
            s[0].resident_bytes(4096),
            12_288,
            "занято 3 страницы, а не 256 MiB"
        );
        assert_eq!(s[0].swapped_bytes(4096), 4_096);
    }

    /// Отрицательный ключ (`IPC_PRIVATE`/старший бит) — не повод терять сегмент из учёта.
    #[test]
    fn test_parse_sysvipc_shm_keeps_negative_key() {
        let t = "       key      shmid perms                  size  cpid  lpid nattch\n\
                    -255     32768  0600                    4096   999     0      1          0     0     0     0          0          0          0                     1                     0\n";
        let s = parse_sysvipc_shm(t);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].key, -255);
    }

    #[test]
    fn test_shm_holders_detects_memfd_and_deleted_flag() {
        let maps = "7f00-7f10 rw-s 00000000 00:1a 5 /dev/shm/pulse-shm-1\n\
                    7f20-7f30 rw-s 0 00:01 9 /memfd:wayland (deleted)\n\
                    7f40-7f50 r-xp 0 08:01 3 /usr/lib/libc.so.6\n";
        let h = shm_holders(maps, 42);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0], ("/dev/shm/pulse-shm-1".to_string(), false, 42));
        assert_eq!(h[1], ("/memfd:wayland".to_string(), true, 42));
    }

    #[test]
    fn test_parse_mounts_empty() {
        assert!(parse_mounts("").is_empty());
    }
}
