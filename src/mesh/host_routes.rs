//! ホスト名の条件（Linkerd の HTTPRoute・GRPCRoute の `hosts`）の在るルートの表。
//!
//! 要求の名前に当たる条件を、完全一致 → 長い接尾辞 → 短い接尾辞 → 条件なしの順に見て、最初に当たったルートを使う（ある条件のルートが
//! 1 つも当たらなければ、次の条件へ進む）。ルートの本体は [`super::model::RouteTable`] の最初の仮想ホストに 1 つずつ在り、この表は添字だけを
//! 持つ。大きさは、ルートの数 + 条件の数に比例する（条件ごとにルートを写すと、短い設定で大きなメモリを使わせられる）。

use super::model::{Matched, MeshRoute, Unevaluable};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

/// ホスト名の条件（小文字・末尾の `.` 無し）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    Exact(String),
    /// `*.example.com` = `.example.com`（1 つ以上のラベルが前に付く名前。`example.com` 自身には当たらない）
    Suffix(String),
    /// 条件の無いルート（名前の無い接続・要求にも当たる）
    Any,
}

/// 同じホスト名の条件を持つルート（制御プレーンの HTTPRoute 1 つ）。`hosts` が空なら、どの名前にも当たる
pub struct HostGroup {
    pub hosts: Vec<HostPattern>,
    pub routes: Vec<MeshRoute>,
}

#[derive(Debug)]
pub struct HostRoutes {
    /// 組ごとのルートの範囲（空の組は無い。中は強い順）
    groups: Vec<Range<usize>>,
    /// ルートごとの、全体での順位（小さい方が強い）
    rank: Vec<u32>,
    /// 完全一致の名前 → 組（名前の順）。どの条件の組も、最も強いルートの順に並ぶ
    exact: Vec<(String, Vec<u32>)>,
    /// 接尾辞 → 組（長い順）
    suffix: Vec<(String, Vec<u32>)>,
    /// 条件の無い組
    any: Vec<u32>,
}

impl HostRoutes {
    /// 組から、表と、表が指すルートの並びを作る。`strength` は大きい方が強く、同じなら先のルート
    pub fn new<K: Ord>(
        input: Vec<HostGroup>,
        strength: impl Fn(&MeshRoute) -> K,
    ) -> (Self, Vec<MeshRoute>) {
        let mut routes: Vec<MeshRoute> = Vec::new();
        let mut groups: Vec<Range<usize>> = Vec::new();
        let mut exact: HashMap<String, Vec<u32>> = HashMap::new();
        let mut suffix: HashMap<String, Vec<u32>> = HashMap::new();
        let mut any: Vec<u32> = Vec::new();
        for mut g in input {
            if g.routes.is_empty() {
                continue;
            }
            g.routes.sort_by_key(|r| Reverse(strength(r)));
            let id = groups.len() as u32;
            let start = routes.len();
            routes.append(&mut g.routes);
            groups.push(start..routes.len());
            if g.hosts.is_empty() {
                g.hosts.push(HostPattern::Any);
            }
            for h in g.hosts {
                let ids = match h {
                    HostPattern::Exact(n) => exact.entry(n).or_default(),
                    HostPattern::Suffix(s) => suffix.entry(s).or_default(),
                    HostPattern::Any => &mut any,
                };
                // 1 つのルートに同じ名前が 2 度在っても、組は 1 度だけ
                if ids.last() != Some(&id) {
                    ids.push(id);
                }
            }
        }
        let mut order: Vec<usize> = (0..routes.len()).collect();
        order.sort_by_key(|&i| Reverse(strength(&routes[i])));
        let mut rank = vec![0u32; routes.len()];
        for (n, i) in order.into_iter().enumerate() {
            rank[i] = n as u32;
        }
        let strongest_first = |ids: &mut Vec<u32>| {
            ids.sort_by_key(|&g| rank[groups[g as usize].start]);
        };
        let mut exact: Vec<_> = exact.into_iter().collect();
        let mut suffix: Vec<_> = suffix.into_iter().collect();
        for (_, ids) in exact.iter_mut().chain(suffix.iter_mut()) {
            strongest_first(ids);
        }
        strongest_first(&mut any);
        exact.sort();
        suffix.sort_by_key(|(s, _)| Reverse(s.len()));
        let table = HostRoutes {
            groups,
            rank,
            exact,
            suffix,
            any,
        };
        (table, routes)
    }

    /// `name`（port・末尾の `.` 無し。大文字を含んでよい。名前の無い要求は空）の要求に使うルートの添字。`routes` は
    /// [`HostRoutes::new`] が返した並び。評価できないルートに依るなら `Err`（弱いルートへ進まない）
    pub fn find(
        &self,
        routes: &[MeshRoute],
        name: &[u8],
        matches: impl Fn(&MeshRoute) -> Matched,
    ) -> Result<Option<usize>, Unevaluable> {
        let lower = || name.iter().map(|b| b.to_ascii_lowercase());
        if let Ok(i) = self.exact.binary_search_by(|(n, _)| n.bytes().cmp(lower())) {
            if let Some(r) = self.strongest(&self.exact[i].1, routes, &matches)? {
                return Ok(Some(r));
            }
        }
        for (suffix, ids) in &self.suffix {
            let hit = name.len() > suffix.len()
                && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes());
            if hit {
                if let Some(r) = self.strongest(ids, routes, &matches)? {
                    return Ok(Some(r));
                }
            }
        }
        self.strongest(&self.any, routes, &matches)
    }

    /// 組 `ids` のルートのうち、当たる物で最も強い物
    fn strongest(
        &self,
        ids: &[u32],
        routes: &[MeshRoute],
        matches: impl Fn(&MeshRoute) -> Matched,
    ) -> Result<Option<usize>, Unevaluable> {
        let mut best: Option<(u32, Result<usize, Unevaluable>)> = None;
        'groups: for &g in ids {
            let range = self.groups[g as usize].clone();
            for i in range.clone() {
                let rank = self.rank[i];
                if best.as_ref().is_some_and(|(b, _)| *b < rank) {
                    // 組は最も強いルートの順なので、先頭で負けたら、後の組も全部負ける
                    if i == range.start {
                        break 'groups;
                    }
                    break;
                }
                match matches(&routes[i]) {
                    Ok(false) => {}
                    m => {
                        best = Some((rank, m.map(|_| i)));
                        break;
                    }
                }
            }
        }
        best.map(|(_, m)| m).transpose()
    }

    /// 条件が指す組の総数（大きさの確かめ）
    #[cfg(all(test, feature = "mesh-linkerd"))]
    pub(crate) fn entries(&self) -> usize {
        let named = self.exact.iter().chain(&self.suffix);
        named.map(|(_, ids)| ids.len()).sum::<usize>() + self.any.len()
    }
}
