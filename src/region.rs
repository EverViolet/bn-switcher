use serde::{Deserialize, Serialize};

/// All regions unlocked in `Battle.net.config` `LoginSettings.AllowedRegions`.
pub const ALL_ALLOWED_REGIONS: &str = "CN;US;EU;KR";

/// All locales unlocked in `Battle.net.config` `LoginSettings.AllowedLocales`.
pub const ALL_ALLOWED_LOCALES: &str =
    "zhCN;zhTW;enUS;enGB;koKR;deDE;esES;esMX;frFR;itIT;plPL;ptBR;ruRU";

/// Official Battle.net server regions verified from Battle.net 2.54.0 catalog cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Region {
    Cn,
    Kr,
    Us,
    Eu,
}

impl Region {
    pub const ALL: [Region; 4] = [Region::Cn, Region::Kr, Region::Us, Region::Eu];

    /// Region code expected by `Services.LastLoginRegion` and `--setregion=`.
    pub const fn code(self) -> &'static str {
        match self {
            Region::Cn => "CN",
            Region::Kr => "KR",
            Region::Us => "US",
            Region::Eu => "EU",
        }
    }

    /// Friendly Chinese + code label for UI display.
    pub const fn label_zh(self) -> &'static str {
        match self {
            Region::Cn => "中国 (CN)",
            Region::Kr => "亚洲 (KR/TW)",
            Region::Us => "美洲 (US)",
            Region::Eu => "欧洲 (EU)",
        }
    }

    /// Short badge text.
    pub const fn short_zh(self) -> &'static str {
        match self {
            Region::Cn => "国服 CN",
            Region::Kr => "亚服 KR",
            Region::Us => "美服 US",
            Region::Eu => "欧服 EU",
        }
    }

    /// Battle.net Game Service (`Services.LastLoginAddress`) endpoint.
    pub const fn bgs_address(self) -> &'static str {
        match self {
            Region::Cn => "cn.actual.battlenet.com.cn",
            Region::Kr => "kr.actual.battle.net",
            Region::Us => "us.actual.battle.net",
            Region::Eu => "eu.actual.battle.net",
        }
    }

    /// UnifiedAuth / Tassadar login host (`Services.LastLoginTassadar`).
    pub const fn tassadar_host(self) -> &'static str {
        match self {
            Region::Cn => "account.battlenet.com.cn",
            Region::Kr | Region::Us | Region::Eu => "account.battle.net",
        }
    }

    /// Accent color (RGB) for UI badges.
    pub const fn badge_rgb(self) -> (u8, u8, u8) {
        match self {
            Region::Cn => (214, 69, 65),   // Crimson red
            Region::Kr => (0, 174, 239),   // Battle.net cyan
            Region::Us => (66, 133, 244),  // Royal blue
            Region::Eu => (155, 89, 182),  // Amethyst purple
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "CN" | "CHINA" | "ZHCN" => Some(Region::Cn),
            "KR" | "TW" | "ASIA" | "APAC" => Some(Region::Kr),
            "US" | "AMERICAS" | "NA" => Some(Region::Us),
            "EU" | "EUROPE" => Some(Region::Eu),
            _ => None,
        }
    }
}

impl std::fmt::Display for Region {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label_zh())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_endpoints_match_catalog() {
        assert_eq!(Region::Cn.bgs_address(), "cn.actual.battlenet.com.cn");
        assert_eq!(Region::Cn.tassadar_host(), "account.battlenet.com.cn");
        assert_eq!(Region::Kr.bgs_address(), "kr.actual.battle.net");
        assert_eq!(Region::Kr.tassadar_host(), "account.battle.net");
        assert_eq!(Region::Us.bgs_address(), "us.actual.battle.net");
        assert_eq!(Region::Eu.bgs_address(), "eu.actual.battle.net");
    }

    #[test]
    fn parse_region_aliases() {
        assert_eq!(Region::from_code("cn"), Some(Region::Cn));
        assert_eq!(Region::from_code("TW"), Some(Region::Kr));
        assert_eq!(Region::from_code("asia"), Some(Region::Kr));
        assert_eq!(Region::from_code("US"), Some(Region::Us));
        assert_eq!(Region::from_code("EU"), Some(Region::Eu));
        assert_eq!(Region::from_code("unknown"), None);
    }
}
