//! Парсер `/proc/meminfo` — источник истины для сверки баланса реестра.
use std::collections::BTreeMap;

#[derive(Debug, Default, PartialEq)]
pub struct MemInfo {
    pub fields: BTreeMap<String, u64>, // значения в KiB, как в исходнике
}

impl MemInfo {
    pub fn mem_total_kb(&self) -> u64 {
        self.fields.get("MemTotal").copied().unwrap_or(0)
    }
    pub fn get(&self, key: &str) -> Option<u64> {
        self.fields.get(key).copied()
    }
}

pub fn parse(text: &str) -> MemInfo {
    let mut fields = BTreeMap::new();
    for line in text.lines() {
        let (name, rest) = match line.split_once(':') {
            Some(x) => x,
            None => continue,
        };
        // Нераспарсившееся значение — это «нет измерения», а не ноль: молчаливый
        // ноль съел бы байты из баланса и превратил бы дыру в «всё учтено».
        let Some(val) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        fields.insert(name.to_string(), val);
    }
    MemInfo { fields }
}

pub fn read() -> anyhow::Result<MemInfo> {
    let mut mi = parse(&std::fs::read_to_string("/proc/meminfo")?);
    // Zspages (zsmalloc, используется zram) нет в /proc/meminfo —
    // читаем из /proc/vmstat. Если vmstat недоступен или поле
    // отсутствует — Zspages останется None и уйдёт в unaccounted.
    if let Ok(vmstat) = std::fs::read_to_string("/proc/vmstat") {
        for line in vmstat.lines() {
            let (key, val) = match line.split_once(' ') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => continue,
            };
            if key == "nr_zspages" {
                if let Ok(pages) = val.parse::<u64>() {
                    // vmstat считает в страницах → переводим в KiB
                    mi.fields.insert("Zspages".to_string(), pages * 4);
                }
                break;
            }
        }
    }
    Ok(mi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_extracts_mem_total() {
        let m = parse("MemTotal:       16384000 kB\nMemFree:         1024 kB\n");
        assert_eq!(m.mem_total_kb(), 16_384_000);
    }

    #[test]
    fn test_parse_handles_units_and_garbage() {
        let m = parse("HugePages_Total:       0\nBogus:\nMemAvailable:   8192 kB\n");
        assert_eq!(m.get("MemAvailable"), Some(8192));
        assert_eq!(m.get("HugePages_Total"), Some(0));
    }

    #[test]
    fn test_parse_empty() {
        assert!(parse("").fields.is_empty());
    }
}
