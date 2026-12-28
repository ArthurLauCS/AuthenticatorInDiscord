//! 条目列表和它的明文格式；磁贴用 DPAPI 加密后存盘。
//! 首行 `next|下一个编号`，之后每行一条，字段用制表符分隔：编号、显示名、发行方、账号、Base32 密钥、算法、位数、周期、是否隐藏（1 = 隐藏）、
//! 游戏登录账号、密码、是否显示登录按钮（1 = 显示）。后面几列没有时按不隐藏、没设登录处理。

use crate::{Account, Algo, Otp, base32_decode, base32_encode};

#[derive(Clone, PartialEq, Debug)]
pub struct Entry {
    /// 不随改名、排序变化，菜单、改名框靠它找条目
    pub id: u32,
    /// 显示名（磁贴的行名），可改；可以带 emoji
    pub label: String,
    pub issuer: String,
    pub name: String,
    pub otp: Otp,
    /// 隐藏的不删，磁贴上收在展开按钮下面；排序在显示的、隐藏的两组里各排各的
    pub hidden: bool,
    /// 用这个验证码登录的游戏账号和密码，空 = 没设
    pub user: String,
    pub pass: String,
    /// 行上显示登录按钮；设了账号密码才能开
    pub login: bool,
}

#[derive(Default, Debug, PartialEq)]
pub struct Vault {
    pub entries: Vec<Entry>,
    /// 编号只增不复用：条目删掉后，还开着的菜单、改名框不会指到后来导入的条目
    next: u32,
}

impl Entry {
    /// 账号密码都设了
    pub fn can_login(&self) -> bool {
        !self.user.is_empty() && !self.pass.is_empty()
    }
}

/// 名字里的制表符、换行会破坏存储格式，换成空格
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string()
}

impl Vault {
    pub fn parse(s: &str) -> Vault {
        let mut v = Vault::default();
        for l in s.lines() {
            if let Some(n) = l.strip_prefix("next|") {
                v.next = n.parse().unwrap_or(0);
                continue;
            }
            let f: Vec<&str> = l.split('\t').collect();
            let [id, label, issuer, name, secret, algo, digits, period, ..] = f[..] else { continue };
            let (Ok(id), Some(secret), Some(algo), Ok(digits), Ok(period)) = (id.parse(), base32_decode(secret), Algo::from_name(algo), digits.parse(), period.parse()) else { continue };
            let col = |i: usize| f.get(i).copied().unwrap_or_default();
            let (hidden, user, pass, login) = (col(8) == "1", col(9).into(), col(10).into(), col(11) == "1");
            v.entries.push(Entry { id, label: label.into(), issuer: issuer.into(), name: name.into(), otp: Otp { secret, algo, digits, period }, hidden, user, pass, login });
        }
        v.next = v.next.max(v.entries.iter().map(|e| e.id + 1).max().unwrap_or(1));
        v
    }

    pub fn to_text(&self) -> String {
        let mut s = format!("next|{}\n", self.next);
        for e in &self.entries {
            let o = &e.otp;
            s += &format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", e.id, e.label, e.issuer, e.name, base32_encode(&o.secret), o.algo.name(), o.digits, o.period, u8::from(e.hidden), e.user, e.pass, u8::from(e.login));
        }
        s
    }

    /// 导入账号，追加到末尾。已有相同验证器（同一批里重复的也算）的跳过，保留原来的名字。返回 (新增数, 重复数)
    pub fn import(&mut self, accounts: Vec<Account>) -> (usize, usize) {
        let before = self.entries.len();
        let total = accounts.len();
        for a in accounts {
            if self.entries.iter().any(|e| e.otp == a.otp) {
                continue;
            }
            let (issuer, name) = (clean(&a.issuer), clean(&a.name));
            let label = if issuer.is_empty() { name.clone() } else { issuer.clone() };
            self.next = self.next.max(1);
            self.entries.push(Entry { id: self.next, label, issuer, name, otp: a.otp, hidden: false, user: String::new(), pass: String::new(), login: false });
            self.next += 1;
        }
        let added = self.entries.len() - before;
        (added, total - added)
    }

    /// 导入二维码里的文字（otpauth 链接或 Google 验证器导出链接）。一条都认不出时返回 None，否则返回 (新增数, 重复数, 不支持数)
    pub fn import_uris(&mut self, uris: &[String]) -> Option<(usize, usize, usize)> {
        let parsed: Vec<_> = uris.iter().filter_map(|u| crate::parse(u)).collect();
        if parsed.is_empty() {
            return None;
        }
        let unsupported = parsed.iter().map(|p| p.unsupported).sum();
        let (added, dup) = self.import(parsed.into_iter().flat_map(|p| p.accounts).collect());
        Some((added, dup, unsupported))
    }

    pub fn get(&self, id: u32) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// 改显示名；清理后为空时不改，返回是否改了
    pub fn rename(&mut self, id: u32, label: &str) -> bool {
        let label = clean(label);
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if !label.is_empty() => {
                e.label = label;
                true
            }
            _ => false,
        }
    }

    /// 换账号时清除原账号的密码并关闭登录按钮。
    pub fn set_user(&mut self, id: u32, user: &str) -> bool {
        let user = clean(user);
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.user != user => {
                e.pass.clear();
                e.login = false;
                e.user = user;
                true
            }
            _ => false,
        }
    }

    /// 改密码：只去掉会破坏存储格式的控制字符，首尾空格算密码的一部分；空的不改，没设账号时不改
    pub fn set_pass(&mut self, id: u32, pass: &str) -> bool {
        let pass: String = pass.chars().filter(|c| !c.is_control()).collect();
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if !pass.is_empty() && !e.user.is_empty() && e.pass != pass => {
                e.pass = pass;
                true
            }
            _ => false,
        }
    }

    /// 开关登录按钮；账号密码没设全时开不了
    pub fn set_login(&mut self, id: u32, on: bool) -> bool {
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.login != on && (!on || e.can_login()) => {
                e.login = on;
                true
            }
            _ => false,
        }
    }

    pub fn remove(&mut self, id: u32) -> bool {
        let n = self.entries.len();
        self.entries.retain(|e| e.id != id);
        self.entries.len() != n
    }

    /// 隐藏或取消隐藏；位置不变，回到另一组里原来的前后顺序
    pub fn hide(&mut self, id: u32, hidden: bool) -> bool {
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.hidden != hidden => {
                e.hidden = hidden;
                true
            }
            _ => false,
        }
    }

    /// 挪到同组（显示的或隐藏的）第 to 个；另一组的顺序不变
    pub fn place(&mut self, id: u32, to: usize) -> bool {
        let Some(i) = self.entries.iter().position(|e| e.id == id) else { return false };
        let h = self.entries[i].hidden;
        // 先取出再插到目标原来的下标：往后挪时落在目标后面，往前挪时落在前面，都正好是组里第 to 个
        let Some(j) = self.entries.iter().enumerate().filter(|(_, e)| e.hidden == h).nth(to).map(|(j, _)| j) else { return false };
        if i == j {
            return false;
        }
        let e = self.entries.remove(i);
        self.entries.insert(j, e);
        true
    }

    /// 在组里往前（-1）或往后（+1）挪一位；到头了不动
    pub fn shift(&mut self, id: u32, delta: isize) -> bool {
        let Some(h) = self.get(id).map(|e| e.hidden) else { return false };
        let k = self.entries.iter().filter(|e| e.hidden == h).position(|e| e.id == id).unwrap_or(0);
        k.checked_add_signed(delta).is_some_and(|to| self.place(id, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acc(issuer: &str, name: &str, secret: u8) -> Account {
        Account { issuer: issuer.into(), name: name.into(), otp: Otp { secret: vec![secret; 10], algo: Algo::Sha1, digits: 6, period: 30 } }
    }

    #[test]
    fn import_dedup_roundtrip() {
        let mut v = Vault::default();
        assert_eq!(v.import(vec![acc("GitHub", "me", 1), acc("", "bob\tx", 2), acc("Dup", "same secret", 1)]), (2, 1));
        assert_eq!(v.entries.iter().map(|e| (e.id, e.label.as_str())).collect::<Vec<_>>(), [(1, "GitHub"), (2, "bob x")]);
        // 再次导入相同密钥：跳过，保留改过的名字
        assert!(v.rename(1, "🐻 熊熊子"));
        assert!(!v.rename(1, " \t "));
        assert_eq!(v.import(vec![acc("GitHub", "me", 1), acc("New", "n", 3)]), (1, 1));
        assert!(v.shift(3, -1) && !v.shift(1, -1));
        assert!(v.remove(2));
        // 删掉的编号不复用
        v.import(vec![acc("Later", "l", 4)]);
        assert_eq!(v.entries.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 3, 4]);
        let back = Vault::parse(&v.to_text());
        assert_eq!(back, v);
        assert_eq!(back.get(1).unwrap().label, "🐻 熊熊子");
        assert_eq!(Vault::parse("next|9\nbad line\n1\tx\t\t\tNOT-B32!\tSHA1\t6\t30\n").next, 9);
    }

    #[test]
    fn hidden_groups() {
        let mut v = Vault::default();
        v.import((1..=5).map(|i| acc("x", "y", i)).collect());
        let order = |v: &Vault, h: bool| v.entries.iter().filter(|e| e.hidden == h).map(|e| e.id).collect::<Vec<_>>();
        // 隐藏 2、4：显示组 1 3 5，隐藏组 2 4；各组里挪动不影响另一组
        assert!(v.hide(2, true) && v.hide(4, true) && !v.hide(4, true));
        assert!(v.place(5, 0) && v.shift(4, -1));
        assert!(!v.shift(3, 1) && !v.place(1, 3) && !v.place(5, 0));
        assert_eq!((order(&v, false), order(&v, true)), (vec![5, 1, 3], vec![4, 2]));
        // 取消隐藏回到原来的前后位置；存盘再读还在
        assert!(v.hide(2, false));
        let back = Vault::parse(&v.to_text());
        assert_eq!((order(&back, false), order(&back, true)), (vec![5, 1, 2, 3], vec![4]));
        // 旧文件没有隐藏这一列
        assert!(!Vault::parse("1\tx\t\t\tJBSWY3DP\tSHA1\t6\t30\n").entries[0].hidden);
    }

    #[test]
    fn changed_user_cannot_submit_previous_password() {
        let mut v = Vault::default();
        v.import(vec![acc("Game", "me", 1)]);
        assert!(v.set_user(1, "first") && v.set_pass(1, "test") && v.set_login(1, true));
        assert!(!v.set_user(1, " first "));
        assert!(v.get(1).unwrap().can_login());
        assert!(v.set_user(1, "second"));
        let e = v.get(1).unwrap();
        assert!(e.pass.is_empty() && !e.can_login() && !e.login);
    }

    #[test]
    fn login_fields() {
        let mut v = Vault::default();
        v.import(vec![acc("Game", "me", 1), acc("Mail", "me", 2)]);
        // 没账号时设不了密码、开不了按钮
        assert!(!v.set_pass(1, "pw") && !v.set_login(1, true));
        assert!(v.set_user(1, " hero\t01 ") && v.set_pass(1, " p\tw ") && v.set_login(1, true));
        let e = v.get(1).unwrap();
        assert_eq!((e.user.as_str(), e.pass.as_str(), e.login), ("hero 01", " pw ", true));
        // 空密码不改；存盘再读还在，另一条不受影响
        assert!(!v.set_pass(1, "") && !v.set_pass(1, " pw "));
        let back = Vault::parse(&v.to_text());
        assert_eq!(back, v);
        assert!(!back.get(2).unwrap().can_login());
        // 清空账号：密码一起清，按钮关掉
        assert!(v.set_user(1, "  ") && !v.set_user(1, ""));
        let e = v.get(1).unwrap();
        assert!(e.pass.is_empty() && !e.login);
    }

    #[test]
    fn import_uris_counts() {
        let mut v = Vault::default();
        let uris = ["otpauth://totp/A:me?secret=JBSWY3DPEHPK3PXP", "otpauth://hotp/B?secret=JBSWY3DPEHPK3PXP&counter=1", "https://example.invalid"];
        assert_eq!(v.import_uris(&uris.map(String::from)), Some((1, 0, 1)));
        assert_eq!(v.import_uris(&uris[..1].iter().map(|s| s.to_string()).collect::<Vec<_>>()), Some((0, 1, 0)));
        assert_eq!(v.import_uris(&["hello".into()]), None);
        assert_eq!(v.import_uris(&[]), None);
    }
}
