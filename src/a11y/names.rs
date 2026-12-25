//! 按用户说的名字找应用。与平台无关，也不依赖本 crate 的其他模块。
//!
//! 原则：拿不准就不选。开错应用（没装微信却打开了企业微信）比多问一次严重得多。

#[derive(Debug, PartialEq)]
pub enum Pick {
    /// 就是它（下标）
    One(usize),
    /// 对不上或不止一个：名字相近的几个，让模型自己选
    Unsure(Vec<usize>),
}

/// 每个候选可以有几个名字（显示名、文件名、进程名），第一个是给人看的
pub fn pick(candidates: &[Vec<String>], wanted: &str) -> Pick {
    let wanted = normalize(wanted);
    let bare = strip_generic(&wanted);
    if bare.is_empty() {
        return Pick::Unsure(Vec::new());
    }
    let all: Vec<Vec<String>> = candidates.iter().map(|names| names.iter().map(|n| normalize(n)).collect()).collect();
    let find = |test: &dyn Fn(&str) -> bool| -> Vec<usize> {
        (0..all.len()).filter(|&i| all[i].iter().any(|n| !n.is_empty() && test(n))).collect()
    };
    for name in [wanted.as_str(), bare] {
        if let Some(&i) = find(&|n| n == name).first() {
            return Pick::One(i);
        }
    }
    // 只说了一部分：英文按整个单词算（Chrome → Google Chrome，但 Code 不是 Xcode）
    let partial = find(&|n| has_word(n, bare));
    if let [i] = partial[..] {
        return Pick::One(i);
    }
    let mut similar = partial;
    for i in find(&|n| related(n, bare)) {
        if !similar.contains(&i) {
            similar.push(i);
        }
    }
    similar.truncate(8);
    Pick::Unsure(similar)
}

/// 没选中时告诉模型的话
pub fn unsure_message(candidates: &[Vec<String>], similar: &[usize], wanted: &str) -> String {
    let names: Vec<&str> = similar.iter().filter_map(|&i| candidates[i].first()).map(String::as_str).collect();
    if names.is_empty() {
        format!("没有找到名叫「{wanted}」的应用。换成它的中文名或英文名再试一次；还是没有，就告诉用户没找到，不要用系统搜索框去找")
    } else {
        format!("没有正好叫「{wanted}」的应用，名字相近的有：{}。确定是其中一个就用完整名字再调用一次，拿不准就问用户", names.join("、"))
    }
}

fn normalize(name: &str) -> String {
    let name = name.trim().to_lowercase();
    let name = [".app", ".exe", ".lnk"].iter().find_map(|s| name.strip_suffix(s)).unwrap_or(&name);
    name.trim().to_string()
}

/// 「微信应用」「Chrome 浏览器」→ 去掉泛称
fn strip_generic(name: &str) -> &str {
    ["应用程序", "应用", "软件", "程序", "客户端", "浏览器", " app"]
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}

/// `name` 里有没有整个单词 `word`。只用于英文：中文没有词的边界，「微信」会对上「企业微信」
fn has_word(name: &str, word: &str) -> bool {
    word.is_ascii()
        && name.match_indices(word).any(|(at, _)| {
            let before = name[..at].chars().next_back();
            let after = name[at + word.len()..].chars().next();
            ![before, after].into_iter().flatten().any(|c| c.is_ascii_alphanumeric())
        })
}

/// 沾边：一个包含另一个。只用来给模型提示
fn related(name: &str, wanted: &str) -> bool {
    let long = |s: &str| s.chars().count() >= 2;
    long(wanted) && name.contains(wanted) || long(name) && wanted.contains(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps(names: &[&[&str]]) -> Vec<Vec<String>> {
        names.iter().map(|n| n.iter().map(|s| s.to_string()).collect()).collect()
    }

    #[test]
    fn picks_the_named_app() {
        let a = apps(&[&["企业微信", "WeCom"], &["微信", "WeChat"], &["Google Chrome"], &["文本编辑", "TextEdit"], &["Xcode"], &["Visual Studio Code"]]);
        for (wanted, i) in [
            ("微信", 1), ("wechat", 1), ("微信应用", 1), ("Chrome", 2), ("chrome 浏览器", 2), ("Google Chrome.app", 2),
            ("文本编辑", 3), ("TextEdit", 3), ("xcode", 4), ("Code", 5), ("企业微信", 0),
        ] {
            assert_eq!(pick(&a, wanted), Pick::One(i), "{wanted}");
        }
    }

    #[test]
    fn never_opens_a_lookalike() {
        // 没装微信：不能去开企业微信；反过来也一样
        let a = apps(&[&["企业微信", "WeCom"], &["Xcode"]]);
        assert_eq!(pick(&a, "微信"), Pick::Unsure(vec![0]));
        assert_eq!(pick(&a, "Code"), Pick::Unsure(vec![1]));
        assert_eq!(pick(&apps(&[&["微信", "WeChat"]]), "企业微信"), Pick::Unsure(vec![0]));
        // 不止一个：让模型选
        let a = apps(&[&["Microsoft Word"], &["Microsoft Excel"]]);
        assert_eq!(pick(&a, "Microsoft"), Pick::Unsure(vec![0, 1]));
        assert!(unsure_message(&a, &[0, 1], "Microsoft").contains("Microsoft Word、Microsoft Excel"));
        assert_eq!(pick(&a, "照片"), Pick::Unsure(vec![]));
        assert_eq!(pick(&a, "  "), Pick::Unsure(vec![]));
    }
}
