//! 已认证设备报告自己的显示名，不改变身份公钥或配对关系。

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) struct DeviceHello {
    pub version: u8,

    pub name: String,

    /// 位 0：支持短语 V2 的 LWW 条目与墓碑。旧端忽略未知字段，旧端来信缺省为 0。
    #[serde(default)]
    pub capabilities: u32,
}

impl DeviceHello {
    pub fn valid(&self) -> bool {
        self.version == 1
            && !self.name.trim().is_empty()
            && self.name.len() <= 256
            && !self.name.chars().any(char::is_control)
    }
}
