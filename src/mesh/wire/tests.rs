//! 走査（`wire.rs`）と表（`#[derive(WireKnown)]`）の試験（F-431）。

use super::*;
use prost::encoding::{encode_key, encode_varint, WireType};
use prost::Message;
use std::collections::HashMap;
use veil_macros::WireKnown;

/// メッシュの型で使う属性の形を全部持つ、自分を含む型
#[derive(Clone, PartialEq, prost::Message, WireKnown)]
#[wire(refuse)]
#[wire(ignore(31, "max_redirects", "veil never follows a redirect"))]
#[wire(warn(38, "append_host"), deny(34, "redirect_policy"))]
#[wire(ignore_default(23, "max_timeout", warn))]
#[wire(ignore_default(24, "strict", deny))]
struct Node {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(int32, tag = "2")]
    #[wire(values(0..=2, 5))]
    action: i32,
    #[prost(message, optional, boxed, tag = "3")]
    child: Option<Box<Node>>,
    #[prost(message, repeated, tag = "4")]
    items: Vec<Node>,
    #[prost(map = "string, message", tag = "5")]
    labels: HashMap<String, Leaf>,
    #[prost(map = "string, string", tag = "6")]
    notes: HashMap<String, String>,
    #[prost(oneof = "node::Pick", tags = "10, 7, 8, 9")]
    pick: Option<node::Pick>,
    #[prost(message, optional, tag = "11")]
    free: Option<Free>,
    #[prost(int32, repeated, tag = "12")]
    #[wire(values(0..=1), warn)]
    modes: Vec<i32>,
    #[prost(message, optional, tag = "13")]
    leaf: Option<Leaf>,
    #[prost(message, optional, tag = "14")]
    scalars: Option<Scalars>,
}

mod node {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Pick {
        #[prost(bool, tag = "7")]
        Flag(bool),
        #[prost(message, tag = "8")]
        LeafMatch(super::Leaf),
        #[prost(int32, tag = "9")]
        #[wire(values(0..=1))]
        Mode(i32),
        #[prost(message, tag = "10")]
        NotRule(Box<super::Node>),
    }
}

#[derive(Clone, PartialEq, prost::Message, WireKnown)]
#[wire(warn, deny(4, "guard"))]
struct Leaf {
    #[prost(int64, tag = "1")]
    n: i64,
}

/// 中を見ない型
#[derive(Clone, PartialEq, prost::Message, WireKnown)]
#[wire(opaque("a free-form value"))]
struct Free {
    #[prost(string, tag = "1")]
    a: String,
}

#[derive(Clone, PartialEq, prost::Message, WireKnown)]
#[wire(refuse)]
struct Scalars {
    #[prost(uint32, tag = "1")]
    a: u32,
    #[prost(uint64, tag = "2")]
    b: u64,
    #[prost(double, tag = "3")]
    c: f64,
    #[prost(float, tag = "4")]
    d: f32,
    #[prost(fixed64, tag = "5")]
    e: u64,
    #[prost(fixed32, tag = "6")]
    f: u32,
    #[prost(bytes = "vec", tag = "7")]
    g: Vec<u8>,
    #[prost(bytes = "vec", repeated, tag = "8")]
    h: Vec<Vec<u8>>,
    #[prost(uint32, repeated, packed = "false", tag = "9")]
    i: Vec<u32>,
    #[prost(string, repeated, tag = "10")]
    j: Vec<String>,
    #[prost(bytes = "bytes", repeated, tag = "11")]
    k: Vec<bytes::Bytes>,
}

#[derive(Clone, PartialEq, prost::Message, WireKnown)]
#[wire(refuse)]
struct Empty {}

/// map の無い、自分を含む型。prost は map の欄のワイヤの種類を見ない（種類が違っても、長さの付く項として読む）ので、
/// 「prost が読める列は走査も読める」は、map の無い型でだけ成り立つ
#[derive(Clone, PartialEq, prost::Message, WireKnown)]
#[wire(refuse)]
struct Tree {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(int32, tag = "2")]
    #[wire(values(0..=2))]
    action: i32,
    #[prost(message, optional, boxed, tag = "3")]
    child: Option<Box<Tree>>,
    #[prost(message, repeated, tag = "4")]
    items: Vec<Tree>,
    #[prost(int32, repeated, tag = "5")]
    #[wire(values(0..=1))]
    modes: Vec<i32>,
    #[prost(oneof = "tree::Pick", tags = "6, 7")]
    pick: Option<tree::Pick>,
    #[prost(message, optional, tag = "8")]
    scalars: Option<Scalars>,
}

mod tree {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Pick {
        #[prost(message, tag = "6")]
        LeafMatch(super::Leaf),
        #[prost(message, tag = "7")]
        NotRule(Box<super::Tree>),
    }
}

/// 長さの付く欄 1 つ
fn len(tag: u32, value: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    encode_key(tag, WireType::LengthDelimited, &mut b);
    encode_varint(value.len() as u64, &mut b);
    b.extend_from_slice(value);
    b
}

/// 数の欄 1 つ
fn int(tag: u32, value: u64) -> Vec<u8> {
    let mut b = Vec::new();
    encode_key(tag, WireType::Varint, &mut b);
    encode_varint(value, &mut b);
    b
}

fn group(tag: u32, inner: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    encode_key(tag, WireType::StartGroup, &mut b);
    b.extend_from_slice(inner);
    encode_key(tag, WireType::EndGroup, &mut b);
    b
}

/// 復号できる列を歩き、見つけた欄を「重さの頭文字 道」で返す
fn found<M: Message + Default + WireKnown>(bytes: &[u8]) -> Vec<String> {
    let (_, u) = decode_lossy::<M>(bytes).expect("prost and the walk read it");
    assert_eq!((u.more_refused, u.more_warned), (0, 0));
    let tell = |c: char, l: &[Unread]| l.iter().map(|u| format!("{c} {u}")).collect::<Vec<_>>();
    [
        tell('R', &u.refused),
        tell('W', &u.warned),
        tell('C', &u.to_close),
    ]
    .concat()
}

fn full() -> Node {
    let leaf = Leaf { n: 7 };
    Node {
        name: "a".into(),
        action: 5,
        child: Some(Box::new(Node {
            pick: Some(node::Pick::NotRule(Box::new(Node {
                pick: Some(node::Pick::Mode(1)),
                ..Default::default()
            }))),
            ..Default::default()
        })),
        items: vec![
            Node::default(),
            Node {
                action: 2,
                ..Default::default()
            },
        ],
        labels: [
            ("k".to_string(), leaf.clone()),
            (String::new(), Leaf::default()),
        ]
        .into(),
        notes: [("a".to_string(), "b".to_string())].into(),
        pick: Some(node::Pick::LeafMatch(leaf.clone())),
        free: Some(Free { a: "x".into() }),
        modes: vec![0, 1, 1],
        leaf: Some(leaf),
        scalars: Some(Scalars {
            a: 1,
            b: u64::MAX,
            c: 1.5,
            d: 2.5,
            e: 3,
            f: 4,
            g: vec![0, 0xff],
            h: vec![vec![], vec![1]],
            i: vec![0, 9],
            j: vec!["z".into()],
            k: vec![bytes::Bytes::from_static(b"\x0b")],
        }),
    }
}

/// 読める欄だけの応答では、指摘が 0 で、結果の入れ物も確保しない
#[test]
fn wire_known_fields_are_not_reported() {
    for m in [full(), Node::default()] {
        let u = unread(Node::spec(), &m.encode_to_vec()).unwrap();
        assert!(u.is_empty(), "{u:?}");
        assert_eq!((u.refused.capacity(), u.warned.capacity()), (0, 0));
        assert_eq!(u.refusal(), None);
    }
}

#[test]
fn wire_unknown_field_is_reported_with_its_path() {
    let x = int(99, 1);
    let entry = |k: &str, v: &[u8]| [len(1, k.as_bytes()), len(2, v)].concat();
    let cases: Vec<(&str, Vec<u8>, &[&str])> = vec![
        ("top", x.clone(), &["R Node.99"]),
        ("nested", len(13, &x), &["W Node.leaf.99"]),
        ("boxed", len(3, &x), &["R Node.child.99"]),
        ("oneof variant", len(8, &x), &["W Node.leaf_match.99"]),
        (
            "boxed oneof variant",
            len(10, &len(3, &x)),
            &["R Node.not_rule.child.99"],
        ),
        (
            "repeated",
            [len(4, b""), len(13, b""), len(4, &x), len(4, &len(4, &x))].concat(),
            &["R Node.items[1].99", "R Node.items[2].items[0].99"],
        ),
        (
            "map value",
            len(5, &entry("k", &x)),
            &["W Node.labels[\"k\"].99"],
        ),
        // 値が先・キーが無い項
        (
            "map value first",
            len(5, &[len(2, &x), len(1, b"z")].concat()),
            &["W Node.labels[\"z\"].99"],
        ),
        (
            "map without a key",
            len(5, &len(2, &x)),
            &["W Node.labels[\"\"].99"],
        ),
        // 項の中の番号には、型の宣言（31 = 無視）を当てない
        (
            "map entry",
            len(6, &[entry("k", b"v"), int(31, 1)].concat()),
            &["R Node.notes[\"k\"].31"],
        ),
        (
            "in an empty message",
            len(14, &len(99, b"")),
            &["R Node.scalars.99"],
        ),
        ("declared", len(34, b"x"), &["R Node.redirect_policy (34)"]),
        ("declared warn", int(38, 1), &["W Node.append_host (38)"]),
        (
            "declared deny in a warn type",
            len(13, &int(4, 1)),
            &["R Node.leaf.guard (4)"],
        ),
        (
            "each wire type",
            [int(90, 0), len(91, b"")].concat(),
            &["R Node.90", "R Node.91"],
        ),
        (
            "fixed",
            vec![0x99, 0x06, 0, 0, 0, 0, 0, 0, 0, 0],
            &["R Node.99"],
        ),
        ("fixed32", vec![0x9d, 0x06, 0, 0, 0, 0], &["R Node.99"]),
        // 中を見ない型
        ("opaque", len(11, &x), &[]),
    ];
    for (what, bytes, want) in cases {
        assert_eq!(found::<Node>(&bytes), want, "{what}");
        // 読める欄の間に在っても同じ
        let mixed = [int(2, 1), bytes, int(2, 2)].concat();
        assert_eq!(found::<Node>(&mixed), want, "{what}, between known fields");
    }
    assert_eq!(found::<Empty>(&len(3, b"")), ["R Empty.3"]);
    assert_eq!(found::<Free>(&x), [""; 0]);
}

/// 長さや書き直しの比べでは当たってしまう形（書き手が既定値を省かない）
#[test]
fn wire_explicit_defaults_are_not_reported() {
    let empty_entry = [len(1, b""), len(2, b"")].concat();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "map entry with a default key",
            len(5, &[len(1, b""), len(2, &int(1, 3))].concat()),
        ),
        (
            "map entry with a default value",
            len(5, &[len(1, b"k"), len(2, b"")].concat()),
        ),
        ("map entry with both defaults", len(5, &empty_entry)),
        (
            "map entry of defaults in a nested value",
            len(5, &len(2, &int(1, 0))),
        ),
        ("empty map entry", len(5, b"")),
        ("string map entry with both defaults", len(6, &empty_entry)),
        ("oneof bool false", int(7, 0)),
        ("oneof enum 0", int(9, 0)),
        ("oneof empty message", len(8, b"")),
        ("empty string", len(1, b"")),
        ("enum 0", int(2, 0)),
        ("empty packed list", len(12, b"")),
        ("nested empty message", len(3, &len(3, b""))),
    ];
    for (what, bytes) in cases {
        assert_eq!(found::<Node>(&bytes), [""; 0], "{what}");
    }
}

#[test]
fn wire_enum_value_out_of_range_is_reported() {
    let minus = -1i64 as u64;
    let cases: Vec<(Vec<u8>, &[&str])> = vec![
        (int(2, 2), &[]),
        (int(2, 5), &[]),
        (int(2, 3), &["R Node.action = 3"]),
        (int(2, 6), &["R Node.action = 6"]),
        (int(2, minus), &["R Node.action = -1"]),
        (len(4, &int(2, 9)), &["R Node.items[0].action = 9"]),
        (int(9, 2), &["R Node.mode = 2"]),
        // 欄の重さは型の既定（断る）より優先。詰めた形・1 つずつの形
        (len(12, &[0, 1, 4]), &["W Node.modes = 4"]),
        (int(12, 4), &["W Node.modes = 4"]),
    ];
    for (bytes, want) in cases {
        assert_eq!(found::<Node>(&bytes), want);
    }
}

#[test]
fn wire_ignore_and_ignore_default() {
    let cases: Vec<(Vec<u8>, &[&str])> = vec![
        // ignore: 値に依らず出さない
        (int(31, 9), &[]),
        (len(31, b"xx"), &[]),
        // ignore_default: 0 と空だけ出さない
        (int(23, 0), &[]),
        (len(23, b""), &[]),
        (int(24, 0), &[]),
        (vec![0xb9, 0x01, 0, 0, 0, 0, 0, 0, 0, 0], &[]),
        (int(23, 1), &["W Node.max_timeout (23)"]),
        (len(23, b"\0"), &["W Node.max_timeout (23)"]),
        (
            vec![0xb9, 0x01, 0, 0, 0, 0, 0, 0, 0, 1],
            &["W Node.max_timeout (23)"],
        ),
        (int(24, 1), &["R Node.strict (24)"]),
        // 中身の在り得る group は、空でも既定値とみなさない
        (group(24, b""), &["R Node.strict (24)"]),
        // 宣言は、その型の番号だけに効く
        (len(3, &int(31, 9)), &[]),
        (len(14, &int(31, 9)), &["R Node.scalars.31"]),
    ];
    for (bytes, want) in cases {
        assert_eq!(found::<Node>(&bytes), want, "{bytes:02x?}");
    }
}

/// 知らない group は読み飛ばし、後ろの欄も見る
#[test]
fn wire_group_is_skipped_and_the_rest_is_read() {
    let g = group(
        50,
        &[int(1, 1), group(2, &len(3, b"abc")), len(4, b"")].concat(),
    );
    let bytes = [g, int(99, 1)].concat();
    assert_eq!(found::<Node>(&bytes), ["R Node.50", "R Node.99"]);
}

#[test]
fn wire_malformed_input_is_an_error() {
    let mut mismatched = Vec::new();
    encode_key(50, WireType::StartGroup, &mut mismatched);
    encode_key(51, WireType::EndGroup, &mut mismatched);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("field number 0", vec![0x00, 0x00]),
        ("wire type 6", vec![0x0e]),
        ("wire type 7", vec![0x0f, 0]),
        ("key over 32 bits", [&[0x80u8; 4][..], &[0x20, 0]].concat()),
        ("key without a value", vec![0x08]),
        ("cut varint", vec![0x08, 0x80]),
        ("11-byte varint", [&[0x08][..], &[0x80; 10], &[0]].concat()),
        (
            "varint over 64 bits",
            [&[0x08][..], &[0xff; 9], &[2]].concat(),
        ),
        ("length past the end", vec![0x0a, 5, b'a']),
        (
            "length of u64::MAX",
            [&[0x0a][..], &[0xff; 9], &[1]].concat(),
        ),
        ("nested length past its message", len(3, &[0x0a, 5, b'a'])),
        ("cut fixed64", vec![0x99, 0x06, 0, 0, 0]),
        ("cut fixed32", vec![0x9d, 0x06, 0]),
        ("group without an end", vec![0x93, 0x03]),
        ("end without a group", vec![0x94, 0x03]),
        ("group closed by another number", mismatched),
        ("message field with a varint", int(3, 1)),
        ("map value with a varint", len(5, &int(2, 1))),
        ("map field with a varint", int(5, 0)),
        ("known field as a group", group(1, b"")),
        ("cut packed list", len(12, &[0x80])),
    ];
    for (what, bytes) in cases {
        assert_eq!(
            unread(Node::spec(), &bytes).err(),
            Some(Unreadable::Malformed),
            "{what}"
        );
    }
    let e = decode_lossy::<Node>(&[0x08]).unwrap_err();
    assert!(e.starts_with("cannot decode Node: "), "{e}");
}

/// どこで切れても・どのバイトが変わっても panic しない。prost が読める列は、走査も読める（読める設定を断らない）
#[test]
fn wire_never_panics_and_reads_what_prost_reads() {
    let tree = Tree {
        name: "a".into(),
        action: 2,
        child: Some(Box::new(Tree {
            pick: Some(tree::Pick::NotRule(Box::default())),
            ..Default::default()
        })),
        items: vec![
            Tree {
                action: 1,
                ..Default::default()
            },
            Tree::default(),
        ],
        modes: vec![0, 1, 1],
        pick: Some(tree::Pick::LeafMatch(Leaf { n: 7 })),
        scalars: full().scalars,
    };
    let mut both_read = 0u32;
    let mut check = |bytes: &[u8]| {
        // 同じ列を 2 つの型で歩く。比べるのは map の無い型だけ
        let _ = unread(Node::spec(), bytes);
        let walk = unread(Tree::spec(), bytes);
        if Tree::decode(bytes).is_ok() {
            assert!(walk.is_ok(), "prost reads it: {bytes:02x?}");
            both_read += 1;
        }
    };
    // 決まった種の擬似乱数（xorshift）。毎回同じ列を試す
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    // map の項は 1 つにする（`HashMap` の並びは実行ごとに変わる）
    let node = Node {
        labels: [("k".to_string(), Leaf { n: 7 })].into(),
        ..full()
    };
    for good in [node.encode_to_vec(), tree.encode_to_vec()] {
        let good = [good, group(60, &int(1, 1)), int(99, 1)].concat();
        for cut in 0..=good.len() {
            check(&good[..cut]);
        }
        for _ in 0..20_000 {
            let mut b = good.clone();
            for _ in 0..1 + next() % 3 {
                let at = (next() % b.len() as u64) as usize;
                b[at] = next() as u8;
            }
            check(&b);
        }
    }
    for _ in 0..20_000 {
        let n = next() % 40;
        let b: Vec<u8> = (0..n).map(|_| next() as u8).collect();
        check(&b);
    }
    // 比べた列が在る（全部が壊れた列だと、何も確かめない）
    assert!(both_read > 1_000, "{both_read}");
}

/// 入れ子は prost と同じ 100 段まで。入力の深さでスタックを使い切らない
#[test]
fn wire_nesting_is_limited_like_prost() {
    fn nest(depth: usize, wrap: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        (0..depth).fold(int(2, 1), |b, _| wrap(&b))
    }
    let child = |b: &[u8]| len(3, b);
    let deep = nest(100, child);
    assert!(Node::decode(&deep[..]).is_ok());
    assert!(unread(Node::spec(), &deep).unwrap().is_empty());
    let deeper = nest(101, child);
    assert!(Node::decode(&deeper[..]).is_err());
    assert_eq!(
        unread(Node::spec(), &deeper).err(),
        Some(Unreadable::TooDeep)
    );

    let groups = |n: usize| nest(n, |b| group(50, b));
    assert!(Node::decode(&groups(99)[..]).is_ok());
    assert!(unread(Node::spec(), &groups(99)).is_ok());
    assert!(Node::decode(&groups(101)[..]).is_err());
    assert_eq!(
        unread(Node::spec(), &groups(101)).err(),
        Some(Unreadable::TooDeep)
    );
    // 始まりだけが 100 万段
    let start = [0x93u8, 0x03].repeat(1_000_000);
    assert_eq!(
        unread(Node::spec(), &start).err(),
        Some(Unreadable::TooDeep)
    );
}

/// 指摘の数と文の長さに上限があり、警告が多くても断る欄は隠れない
#[test]
fn wire_findings_are_bounded() {
    let mut b = Vec::new();
    for i in 0..1_000u32 {
        b.extend(len(13, &int(100 + i, 1)));
    }
    for _ in 0..1_000 {
        b.extend(len(4, &int(99, 1)));
    }
    b.extend(int(34, 1));
    let u = unread(Node::spec(), &b).unwrap();
    assert_eq!(
        (u.warned.len(), u.more_warned),
        (MAX_FOUND, 1_000 - MAX_FOUND)
    );
    assert_eq!(
        (u.refused.len(), u.more_refused),
        (MAX_FOUND, 1_001 - MAX_FOUND)
    );
    assert_eq!(u.refused[63].to_string(), "Node.items[63].99");
    assert_eq!(
        u.refusal().unwrap(),
        "unsupported fields: Node.99 and 937 more"
    );

    // 同じ種類の警告は、最初の道と数だけ
    let same = [
        len(5, &[len(1, b"a"), len(2, &int(9, 1))].concat()),
        len(13, &int(9, 1)),
    ]
    .concat();
    let u = unread(Node::spec(), &same.repeat(500)).unwrap();
    assert_eq!(
        (u.warned.len(), u.warned[0].count, u.more_warned),
        (1, 1_000, 0)
    );
    assert_eq!(u.warned[0].to_string(), "Node.labels[\"a\"].9");
    assert_eq!(u.warned[0].kind(), "Leaf.9");

    // 文に書く種類の数
    let many: Vec<u8> = (70..90).flat_map(|t| int(t, 1)).collect();
    let text = unread(Node::spec(), &many).unwrap().refusal().unwrap();
    assert!(text.ends_with("Node.77 and 12 more"), "{text}");
}

/// 道は名前で取り分けられる。長すぎるキーは別の印になり、文には 1 行に直して出す
#[test]
fn wire_map_keys_in_the_path() {
    let at = |k: &[u8]| {
        let b = len(6, &[len(1, k), int(3, 1)].concat());
        unread(Node::spec(), &b).unwrap().refused.remove(0)
    };
    let u = at(b"ns[a]-policy[b]-rule[0]");
    assert_eq!(
        u.path,
        [
            Seg::Field("notes"),
            Seg::Key("ns[a]-policy[b]-rule[0]".into())
        ]
    );
    assert_eq!(u.kind(), "Node.notes.3");
    assert_eq!(
        at(&[b'k'; MAX_KEY_BYTES]).path[1],
        Seg::Key("k".repeat(MAX_KEY_BYTES))
    );
    let long = at(&[b'k'; MAX_KEY_BYTES + 1]);
    assert_eq!(long.path[1], Seg::LongKey);
    assert_eq!(long.to_string(), "Node.notes[<long key>].3");
    assert_eq!(at(b"\xff").path[1], Seg::LongKey);
    let text = at(b"a\nb").to_string();
    assert!(!text.contains('\n'), "{text}");
}

/// 表は、prost が知っている番号・種類と同じ
#[test]
fn wire_tables_match_prost() {
    assert_matches_prost::<Node>(300);
    assert_matches_prost::<Tree>(300);
    assert_matches_prost::<Leaf>(300);
    assert_matches_prost::<Free>(300);
    assert_matches_prost::<Scalars>(300);
    assert_matches_prost::<Empty>(300);
    let variants = <node::Pick as WireOneof>::VARIANTS;
    let mut tags: Vec<u32> = variants.iter().map(|f| f.tag).collect();
    assert_eq!(tags, [7, 8, 9, 10]);
    assert!(same_tags(&[10, 7, 8, 9], variants));
    assert!(!same_tags(&[7, 8, 9], variants));
    assert!(!same_tags(&[7, 8, 9, 11], variants));
    tags.push(11);
    assert!(!same_tags(&tags, variants));
}

fn any(url: &str, value: Vec<u8>) -> Any {
    Any {
        type_url: url.into(),
        value,
    }
}

#[test]
fn wire_decode_any_and_collect() {
    let url = "type.googleapis.com/test.Node";
    let ((), found) = collect(|| {
        let m: Node = decode_any(&any(url, [int(2, 1), int(38, 1)].concat()), url).unwrap();
        assert_eq!(m.action, 1);
        // 入れ子の `Any` は、呼ぶ側が型を渡した時に見る。内側の `collect` の分は、外側に混ざらない
        let (r, inner) = collect(|| decode_any::<Leaf>(&any("t", int(4, 1)), "t"));
        assert_eq!(r.unwrap_err(), "Leaf: unsupported fields: Leaf.guard (4)");
        // 断って片付けた欄は、外側へ渡さない（宣言の在る番号なので、前の版を残す印も無い）
        assert!(inner.is_empty(), "{inner:?}");
        decode_any::<Leaf>(&any("t", int(5, 1)), "t").unwrap();
        decode_any::<Leaf>(&any("t", int(5, 1)), "t").unwrap();
    });
    assert!(found.refused.is_empty());
    let told: Vec<_> = found
        .warned
        .iter()
        .map(|u| (u.to_string(), u.count))
        .collect();
    assert_eq!(
        told,
        [
            ("Node.append_host (38)".to_string(), 1),
            ("Leaf.5".to_string(), 2)
        ]
    );

    let e = decode_any::<Node>(&any("other\n", vec![]), url).unwrap_err();
    assert!(e.starts_with("expected Node, got \"other"), "{e}");
    assert!(!e.contains('\n'), "{e}");
    let e = decode_any::<Node>(&any(url, vec![0x08]), url).unwrap_err();
    assert!(e.starts_with("cannot decode Node: "), "{e}");
    // 外側の `collect` が無くても落ちない（その場の警告になる）
    assert!(decode_any::<Leaf>(&any("t", int(5, 1)), "t").is_ok());
}

/// 断る欄は文になり、警告だけなら通る。断った欄は外側へ渡さず、宣言の無い番号の種類だけを残す
#[test]
fn wire_settle_refuses() {
    let walk = |b: &[u8]| unread(Node::spec(), b).unwrap();
    let both = [int(34, 1), int(38, 1), int(99, 1), int(34, 2)].concat();
    let (r, found) = collect(|| settle_found::<Node>(walk(&both)));
    assert_eq!(
        r.unwrap_err(),
        "Node: unsupported fields: Node.redirect_policy (34), Node.99"
    );
    assert!(found.refused.is_empty() && found.more_refused == 0);
    assert_eq!(
        (found.warned.len(), &found.keep[..]),
        (1, &["Node.99".to_string()][..])
    );
    let (r, found) = collect(|| settle_found::<Node>(walk(&int(38, 1))));
    assert_eq!((r, found.warned.len()), (Ok(()), 1));
}

/// F-431: 断る欄を道で取り出す。残した道は、取り出した所からの道になる。数だけの物が在る間は取り出さない（外側が全体を断る）
#[test]
fn f431_u4_3_hits_are_taken_by_path() {
    use crate::mesh::xds::proto::RouteConfiguration;
    let at = |i: usize| [Seg::Field("virtual_hosts"), Seg::Index(i)];
    let route = |x: u32| len(3, &int(x, 1));
    let walk = |b: &[u8]| decode_lossy::<RouteConfiguration>(b).unwrap().1;
    let table = [
        len(2, &route(99)),
        len(2, b""),
        len(2, &[route(17), route(98)].concat()),
        int(9, 1),
    ]
    .concat();
    let mut found = walk(&table);
    assert_eq!(found.refused.len(), 4);
    assert_eq!(
        found.refusal_outside("virtual_hosts").unwrap(),
        "unsupported fields: RouteConfiguration.vhds (9)"
    );
    assert!(found.take_under(&at(1)).is_empty());
    let mut third = found.take_under(&at(2));
    assert_eq!(third.refusal_outside("routes"), None);
    let second = third.take_under(&[Seg::Field("routes"), Seg::Index(1)]);
    assert_eq!(
        (third.refused.len(), &second.refused[0].path[..]),
        (1, &[][..])
    );
    assert_eq!(second.handled().keep, ["Route.98"]);
    // 宣言の在る番号は、前の版を残す理由にしない
    assert!(third.handled().is_empty());
    assert_eq!(found.refused.len(), 2);

    let many = [len(2, &route(99).repeat(MAX_FOUND + 1)), len(2, b"")].concat();
    let mut found = walk(&many);
    assert_eq!((found.refused.len(), found.more_refused), (MAX_FOUND, 1));
    assert!(found.take_under(&at(0)).is_empty());
    assert!(found.refusal_outside("virtual_hosts").is_some());
    assert_eq!(found.handled().keep, ["Route.99"]);
}

/// F-431: prost は、繰り返しでない欄の 2 度目のメッセージを前の物へ混ぜる。混ざった物の中の番目は復号した値と合わないので、
/// 道で取り分けられない印を付ける（map の項の 2 つ目の値も）
#[test]
fn f431_u4_3_merged_messages_have_no_position() {
    use crate::mesh::xds::rbac::RbacFilterHttp;
    // `rules` の `policies["p"]` の 1 つ目の permission に、知らない欄の在る `header`
    let header = len(4, &[len(1, b"h"), int(99, 1)].concat());
    let policy = |body: &[u8]| [len(1, b"p"), len(2, body)].concat();
    let rules = |entry: &[u8]| len(1, &len(2, entry));
    let one = rules(&policy(&len(1, &header)));
    let path = |b: &[u8]| {
        let u = decode_lossy::<RbacFilterHttp>(b)
            .unwrap()
            .1
            .refused
            .remove(0);
        u.path
    };
    let normal = path(&one);
    assert_eq!(normal[..2], [Seg::Field("rules"), Seg::Field("policies")]);
    assert_eq!(normal[2], Seg::Key("p".into()));
    let second = path(&[rules(&policy(b"")), one.clone()].concat());
    assert_eq!(second[..2], [Seg::Field("rules"), Seg::Merged]);
    let two = [policy(b""), len(2, &len(1, &header))].concat();
    assert_eq!(path(&rules(&two))[2], Seg::LongKey);
}

/// 制御プレーンから受ける型の表は、全部、prost が知っている番号・種類と同じ（F-431）
#[test]
fn wire_control_plane_tables_match_prost() {
    use crate::mesh::xds::{proto as p, rbac as r};
    use crate::mesh::{accesslog as a, jwt as j, tracing as t};
    assert_matches_prost::<p::Any>(100);
    assert_matches_prost::<p::Duration>(100);
    assert_matches_prost::<p::UInt32Value>(100);
    assert_matches_prost::<p::BoolValue>(100);
    assert_matches_prost::<p::Struct>(100);
    assert_matches_prost::<p::Value>(100);
    assert_matches_prost::<p::ListValue>(100);
    assert_matches_prost::<p::TypedStruct>(100);
    assert_matches_prost::<p::DeltaDiscoveryResponse>(100);
    assert_matches_prost::<p::Resource>(100);
    assert_matches_prost::<p::DiscoveryResponse>(100);
    assert_matches_prost::<p::Locality>(100);
    assert_matches_prost::<p::Metadata>(100);
    assert_matches_prost::<p::Address>(100);
    assert_matches_prost::<p::EnvoyInternalAddress>(100);
    assert_matches_prost::<p::SocketAddress>(100);
    assert_matches_prost::<p::Pipe>(100);
    assert_matches_prost::<p::TransportSocket>(100);
    assert_matches_prost::<p::DataSource>(100);
    assert_matches_prost::<p::HeaderValue>(100);
    assert_matches_prost::<p::HeaderValueOption>(100);
    assert_matches_prost::<p::CidrRange>(100);
    assert_matches_prost::<p::BindConfig>(100);
    assert_matches_prost::<p::FractionalPercent>(100);
    assert_matches_prost::<p::RuntimeFractionalPercent>(100);
    assert_matches_prost::<p::Listener>(100);
    assert_matches_prost::<p::XdsMatcher>(100);
    assert_matches_prost::<p::XdsOnMatch>(100);
    assert_matches_prost::<p::XdsMatcherTree>(100);
    assert_matches_prost::<p::XdsMatchMap>(100);
    assert_matches_prost::<p::XdsIpMatcher>(100);
    assert_matches_prost::<p::XdsIpRangeMatcher>(100);
    assert_matches_prost::<p::InternalUpstreamTransport>(100);
    assert_matches_prost::<p::OriginalDstLbConfig>(100);
    assert_matches_prost::<p::FilterChain>(100);
    assert_matches_prost::<p::FilterChainMatch>(100);
    assert_matches_prost::<p::Filter>(100);
    assert_matches_prost::<p::ListenerFilter>(100);
    assert_matches_prost::<p::Cluster>(100);
    assert_matches_prost::<p::UpstreamFilter>(100);
    assert_matches_prost::<p::CustomClusterType>(100);
    assert_matches_prost::<p::MongoProxy>(100);
    assert_matches_prost::<p::EdsClusterConfig>(100);
    assert_matches_prost::<p::TransportSocketMatch>(100);
    assert_matches_prost::<p::CircuitBreakers>(100);
    assert_matches_prost::<p::Thresholds>(100);
    assert_matches_prost::<p::OutlierDetection>(100);
    assert_matches_prost::<p::ClusterLoadAssignment>(100);
    assert_matches_prost::<p::LocalityLbEndpoints>(100);
    assert_matches_prost::<p::LbEndpoint>(100);
    assert_matches_prost::<p::Endpoint>(100);
    assert_matches_prost::<p::HttpProtocolOptions>(100);
    assert_matches_prost::<p::ExplicitHttpConfig>(100);
    assert_matches_prost::<p::UseDownstreamHttpConfig>(100);
    assert_matches_prost::<p::AutoHttpConfig>(100);
    assert_matches_prost::<p::Http2ProtocolOptions>(100);
    assert_matches_prost::<p::UpstreamHttpProtocolOptions>(100);
    assert_matches_prost::<p::CommonHttpProtocolOptions>(100);
    assert_matches_prost::<p::Empty>(100);
    assert_matches_prost::<p::Unparsed>(100);
    assert_matches_prost::<p::RouteConfiguration>(100);
    assert_matches_prost::<p::VirtualHost>(100);
    assert_matches_prost::<p::Route>(100);
    assert_matches_prost::<p::Decorator>(100);
    assert_matches_prost::<p::RouteMatch>(100);
    assert_matches_prost::<p::HeaderMatcher>(100);
    assert_matches_prost::<p::QueryParameterMatcher>(100);
    assert_matches_prost::<p::Int64Range>(100);
    assert_matches_prost::<p::StringMatcher>(100);
    assert_matches_prost::<p::RegexMatcher>(100);
    assert_matches_prost::<p::RouteAction>(100);
    assert_matches_prost::<p::RegexMatchAndSubstitute>(100);
    assert_matches_prost::<p::WeightedCluster>(100);
    assert_matches_prost::<p::ClusterWeight>(100);
    assert_matches_prost::<p::RetryPolicy>(100);
    assert_matches_prost::<p::RequestMirrorPolicy>(100);
    assert_matches_prost::<p::HashPolicy>(100);
    assert_matches_prost::<p::hash_policy::Header>(100);
    assert_matches_prost::<p::hash_policy::Cookie>(100);
    assert_matches_prost::<p::hash_policy::ConnectionProperties>(100);
    assert_matches_prost::<p::hash_policy::QueryParameter>(100);
    assert_matches_prost::<p::UpgradeConfig>(100);
    assert_matches_prost::<p::ConnectConfig>(100);
    assert_matches_prost::<p::CorsPolicy>(100);
    assert_matches_prost::<p::CorsFilterPolicy>(100);
    assert_matches_prost::<p::RouteFilterConfig>(100);
    assert_matches_prost::<p::RedirectAction>(100);
    assert_matches_prost::<p::DirectResponseAction>(100);
    assert_matches_prost::<p::HttpConnectionManager>(100);
    assert_matches_prost::<p::HcmHttpProtocolOptions>(100);
    assert_matches_prost::<p::HcmUpgradeConfig>(100);
    assert_matches_prost::<p::Percent>(100);
    assert_matches_prost::<p::SetCurrentClientCertDetails>(100);
    assert_matches_prost::<p::Rds>(100);
    assert_matches_prost::<p::HttpFilter>(100);
    assert_matches_prost::<p::ExtensionConfigSource>(100);
    assert_matches_prost::<p::TypedExtensionConfig>(100);
    assert_matches_prost::<p::WasmFilter>(100);
    assert_matches_prost::<p::WasmPluginConfig>(100);
    assert_matches_prost::<p::WasmVmConfig>(100);
    assert_matches_prost::<p::AsyncDataSource>(100);
    assert_matches_prost::<p::StringValue>(100);
    assert_matches_prost::<p::BytesValue>(100);
    assert_matches_prost::<p::TcpProxy>(100);
    assert_matches_prost::<p::tcp_proxy::TunnelingConfig>(100);
    assert_matches_prost::<p::tcp_proxy::WeightedCluster>(100);
    assert_matches_prost::<p::tcp_proxy::ClusterWeight>(100);
    assert_matches_prost::<p::HttpFault>(100);
    assert_matches_prost::<p::FaultDelay>(100);
    assert_matches_prost::<p::FaultAbort>(100);
    assert_matches_prost::<p::DownstreamTlsContext>(100);
    assert_matches_prost::<p::UpstreamTlsContext>(100);
    assert_matches_prost::<p::CommonTlsContext>(100);
    assert_matches_prost::<p::TlsParameters>(100);
    assert_matches_prost::<p::CombinedCertificateValidationContext>(100);
    assert_matches_prost::<p::SdsSecretConfig>(100);
    assert_matches_prost::<p::ConfigSource>(100);
    assert_matches_prost::<p::CertificateValidationContext>(100);
    assert_matches_prost::<p::SubjectAltNameMatcher>(100);
    assert_matches_prost::<p::Secret>(100);
    assert_matches_prost::<p::TlsCertificate>(100);
    assert_matches_prost::<p::WdsWorkload>(100);
    assert_matches_prost::<r::RbacFilterHttp>(100);
    assert_matches_prost::<r::RbacFilterNetwork>(100);
    assert_matches_prost::<r::Rbac>(100);
    assert_matches_prost::<r::Policy>(100);
    assert_matches_prost::<r::Permission>(100);
    assert_matches_prost::<r::permission::Set>(100);
    assert_matches_prost::<r::Principal>(100);
    assert_matches_prost::<r::principal::Set>(100);
    assert_matches_prost::<r::principal::Authenticated>(100);
    assert_matches_prost::<r::FilterStateMatcher>(100);
    assert_matches_prost::<r::PathMatcher>(100);
    assert_matches_prost::<r::Int32Range>(100);
    assert_matches_prost::<r::MetadataMatcher>(100);
    assert_matches_prost::<r::PathSegment>(100);
    assert_matches_prost::<r::ValueMatcher>(100);
    assert_matches_prost::<r::value_matcher::ListMatcher>(100);
    assert_matches_prost::<r::value_matcher::OrMatcher>(100);
    assert_matches_prost::<j::JwtAuthentication>(100);
    assert_matches_prost::<j::JwtProviderProto>(100);
    assert_matches_prost::<j::NormalizePayload>(100);
    assert_matches_prost::<j::JwtHeader>(100);
    assert_matches_prost::<j::JwtClaimToHeader>(100);
    assert_matches_prost::<j::RequirementRule>(100);
    assert_matches_prost::<j::JwtRequirement>(100);
    assert_matches_prost::<j::jwt_requirement::ProviderWithAudiences>(100);
    assert_matches_prost::<j::jwt_requirement::List>(100);
    assert_matches_prost::<a::AccessLogProto>(100);
    assert_matches_prost::<a::FileAccessLog>(100);
    assert_matches_prost::<a::StreamAccessLog>(100);
    assert_matches_prost::<a::SubstitutionFormatString>(100);
    assert_matches_prost::<t::HcmTracingFull>(100);
    assert_matches_prost::<t::TracingHttp>(100);
    assert_matches_prost::<t::CustomTag>(100);
    assert_matches_prost::<t::Literal>(100);
    assert_matches_prost::<t::HeaderTag>(100);
    assert_matches_prost::<t::ZipkinConfig>(100);
    assert_matches_prost::<t::HttpService>(100);
    assert_matches_prost::<t::HttpUri>(100);
}

/// 同じ種類は 1 度だけ出し、応答の中の資源はまとめる。上限を超えたら 1 行だけ出して止める（F-431）
#[test]
fn wire_report_groups_and_logs_each_kind_once() {
    let walk = |b: &[u8]| unread(Node::spec(), b).unwrap();
    let report = |resources: &[(&str, Vec<u8>)]| {
        let mut r = Report::default();
        for (name, b) in resources {
            r.add(name, walk(b));
        }
        r
    };
    let mut told = Told::default();
    let both = [
        ("a\n", [int(38, 1), int(38, 1)].concat()),
        ("b", int(38, 1)),
        ("c", int(34, 1)),
    ];
    assert_eq!(
        told.lines("[xds]", report(&both)),
        [
            "[xds] ignoring unsupported field Node.append_host (38) in \"a\\n\" and 1 more",
            "[xds] ignoring unsupported field Node.redirect_policy (34) in \"c\"",
        ]
    );
    assert!(told.lines("[xds]", report(&both)).is_empty());
    assert_eq!(told.once("a line").as_deref(), Some("a line"));
    assert_eq!(told.once("a line"), None);

    let mut r = Report::default();
    for tag in 1000..1000 + MAX_LOGGED as u32 + 2 {
        r.add("x", walk(&int(tag, 1)));
    }
    let lines = told.lines("[xds]", r);
    // 2 種類は覚えている
    assert_eq!(lines.len(), MAX_LOGGED - 2 + 1);
    assert!(
        lines.last().unwrap().contains("more than 1024 kinds"),
        "{lines:?}"
    );
    assert!(told.lines("[xds]", report(&[("d", int(99, 1))])).is_empty());
    // 欄の種類の枠が尽きても、欄でない行は出る
    assert!(told.once("yet another line").is_some());

    // 欄でない行（外からの型 URL を含む）が枠を使い切っても、欄の種類は出る。尽きた事は 1 行だけ
    let mut told = Told::default();
    for i in 0..MAX_LOGGED {
        assert!(told.once(&format!("line {i}")).is_some());
    }
    let full = told.once("one more").unwrap();
    assert!(full.contains("more than 1024 distinct warnings"), "{full}");
    assert_eq!(told.once("and another"), None);
    assert_eq!(told.once("line 0"), None);
    assert_eq!(told.lines("[xds]", report(&[("d", int(99, 1))])).len(), 1);
}

/// 番号の宣言の強さと名前を、型ごとに確かめる。欄の中身は、中身の在るメッセージ（`ignore` でなければ必ず指摘になる）
fn declared<M: Message + Default + WireKnown>(
    deny: &[(u32, &str)],
    warn: &[(u32, &str)],
    ignore: &[u32],
) {
    let got = |tag: u32| found::<M>(&len(tag, &int(1, 1)));
    for (list, level) in [(deny, "R "), (warn, "W ")] {
        for (tag, name) in list {
            let found = got(*tag);
            assert!(
                found.len() == 1
                    && found[0].starts_with(level)
                    && found[0].ends_with(&format!(".{name} ({tag})")),
                "{level}{name} ({tag}): {found:?}"
            );
        }
    }
    for tag in ignore {
        assert_eq!(got(*tag), Vec::<String>::new(), "{tag}");
    }
}

/// 宣言した番号が、変換が閉じる欄として（ほかの重さでなく）1 件だけ返る
fn declared_close<M: Message + Default + WireKnown>(close: &[(u32, &str)]) {
    for (tag, name) in close {
        let found = found::<M>(&len(*tag, &int(1, 1)));
        assert!(
            found.len() == 1
                && found[0].starts_with("C ")
                && found[0].ends_with(&format!(".{name} ({tag})")),
            "{name} ({tag}): {found:?}"
        );
    }
}

/// F-431: 変換が閉じる欄は、断る欄の数の上限に当てず、総数を残す。中身の無いメッセージも 1 件と数える。受け取られなければ断る欄
#[test]
fn f431_u4_1_fields_to_close_are_counted_and_refused_when_not_taken() {
    use crate::mesh::xds::rbac::Rbac;
    let policies = |leaf: &[u8], n: usize| {
        let permissions: Vec<u8> = (0..n).flat_map(|_| len(1, leaf)).collect();
        // `Rbac.policies`（2）の項
        len(2, &[len(1, b"p"), len(2, &permissions)].concat())
    };
    let walk = |bytes: &[u8]| decode_lossy::<Rbac>(bytes).unwrap().1;
    for (leaf, kept) in [(len(13, b""), MAX_FOUND), (Vec::new(), 0)] {
        let mut u = walk(&policies(&leaf, MAX_FOUND + 1));
        assert!(!u.is_empty() && u.refused.is_empty() && u.more_refused == 0);
        assert!(u.refusal().is_some());
        let (hits, total) = u.take_to_close();
        assert_eq!((hits.len(), total), (kept, MAX_FOUND + 1));
        assert!(u.is_empty() && u.refusal().is_none());
    }
    // 読む枝の葉（`any`）は数えない
    assert!(walk(&policies(&int(3, 1), 2)).is_empty());
}

/// F-431: 閉じた所の文は、同じ文を 1 つにし、上限を超えた分は数だけを残す
#[test]
fn f431_u4_1_closed_lines_are_bounded() {
    let mut a = Unreads::default();
    let mut b = Unreads::default();
    for i in 0..=MAX_FOUND {
        a.add_closed(format!("{i}"));
        b.add_closed("0".into());
    }
    assert_eq!((a.closed.len(), a.more_closed), (MAX_FOUND, 1));
    assert_eq!((b.closed.len(), b.more_closed), (1, 0));
    a.absorb(b);
    assert_eq!((a.closed.len(), a.more_closed), (MAX_FOUND, 1));
}

/// F-431: 制御プレーンの型に宣言した番号。番号と名前は、公開の proto の定義と同じ
#[test]
fn f431_u3b_declared_numbers_have_the_decided_severity() {
    use crate::mesh::xds::{proto as p, rbac as r};
    use crate::mesh::{jwt as j, tracing as t};
    declared::<p::AsyncDataSource>(&[(2, "remote")], &[], &[]);
    declared::<p::BindConfig>(&[], &[(5, "extra_source_addresses")], &[]);
    declared::<p::CertificateValidationContext>(
        &[],
        &[
            (8, "allow_expired_certificate"),
            (10, "trust_chain_verification"),
            (18, "suppress_client_ca_list"),
        ],
        &[19],
    );
    declared::<p::Cluster>(
        &[(59, "transport_socket_matcher")],
        &[
            (30, "upstream_connection_options"),
            (52, "maglev_lb_config"),
        ],
        &[],
    );
    declared::<p::ClusterWeight>(
        &[
            (3, "metadata_match"),
            (10, "typed_per_filter_config"),
            (12, "cluster_header"),
        ],
        &[],
        &[],
    );
    declared::<p::CommonHttpProtocolOptions>(
        &[],
        &[
            (2, "max_headers_count"),
            (3, "max_connection_duration"),
            (4, "max_stream_duration"),
            (5, "headers_with_underscores_action"),
            (7, "max_response_headers_kb"),
            (8, "max_connection_duration_jitter"),
        ],
        &[],
    );
    declared::<p::CommonTlsContext>(
        &[
            (2, "tls_certificates"),
            (9, "tls_certificate_certificate_provider"),
            (11, "tls_certificate_certificate_provider_instance"),
            (14, "tls_certificate_provider_instance"),
            (16, "custom_tls_certificate_selector"),
        ],
        &[(15, "key_log")],
        &[],
    );
    declared::<p::ConfigSource>(
        &[
            (1, "path"),
            (5, "self"),
            (7, "authorities"),
            (8, "path_config_source"),
        ],
        &[],
        &[],
    );
    declared::<p::ConnectConfig>(&[(1, "proxy_protocol_config"), (2, "allow_post")], &[], &[]);
    declared::<p::DataSource>(&[], &[(5, "watched_directory")], &[]);
    declared::<p::DirectResponseAction>(&[(3, "body_format")], &[], &[]);
    declared::<p::DownstreamTlsContext>(
        &[
            (4, "session_ticket_keys"),
            (5, "session_ticket_keys_sds_secret_config"),
        ],
        &[
            (6, "session_timeout"),
            (7, "disable_stateless_session_resumption"),
            (8, "ocsp_staple_policy"),
            (9, "full_scan_certs_on_sni_mismatch"),
            (10, "disable_stateful_session_resumption"),
            (11, "prefer_client_ciphers"),
        ],
        &[],
    );
    declared::<p::Endpoint>(&[], &[(4, "additional_addresses")], &[]);
    declared::<p::ExtensionConfigSource>(&[], &[], &[1]);
    declared::<p::Filter>(&[(5, "config_discovery")], &[], &[]);
    declared::<p::FilterChain>(&[(4, "use_proxy_proto")], &[], &[]);
    declared::<p::FilterChainMatch>(
        &[
            (4, "address_suffix"),
            (5, "suffix_len"),
            (12, "source_type"),
            (13, "direct_source_prefix_ranges"),
        ],
        &[],
        &[],
    );
    declared::<p::HcmHttpProtocolOptions>(
        &[],
        &[
            (7, "max_response_headers_kb"),
            (8, "max_connection_duration_jitter"),
        ],
        &[],
    );
    declared::<p::Http2ProtocolOptions>(
        &[],
        &[
            (2, "max_concurrent_streams"),
            (3, "initial_stream_window_size"),
            (4, "initial_connection_window_size"),
            (15, "connection_keepalive"),
        ],
        &[],
    );
    declared::<p::HttpConnectionManager>(
        &[
            (31, "scoped_routes"),
            (39, "strip_matching_host_port"),
            (42, "strip_any_host_port"),
            (43, "path_normalization_options"),
            (46, "original_ip_detection_extensions"),
            (47, "strip_trailing_host_dot"),
            (50, "typed_header_validation_config"),
            (52, "early_header_mutation_extensions"),
            (60, "forward_client_cert_matcher"),
        ],
        &[
            (6, "add_user_agent"),
            (8, "http_protocol_options"),
            (12, "drain_timeout"),
            (20, "represent_ipv4_remote_address_as_ipv4_mapped_ipv6"),
            (21, "skip_xff_append"),
            (22, "via"),
            (26, "delayed_close_timeout"),
            (29, "max_request_headers_kb"),
            (32, "preserve_external_request_id"),
            (37, "always_set_request_id_in_response"),
            (38, "local_reply_config"),
            (40, "stream_error_on_invalid_http_message"),
            (44, "http3_protocol_options"),
            (48, "scheme_header_transformation"),
            (49, "proxy_status_config"),
            (53, "add_proxy_protocol_connection_state"),
            (54, "access_log_flush_interval"),
            (55, "flush_access_log_on_new_request"),
            (56, "access_log_options"),
            (57, "append_local_overload"),
            (58, "http1_safe_max_connection_duration"),
            (59, "stream_flush_timeout"),
            (61, "forward_proto_config"),
            (62, "drain_timeout_jitter"),
        ],
        &[],
    );
    declared::<p::HttpFault>(
        &[(3, "upstream_cluster"), (5, "downstream_nodes")],
        &[(6, "max_active_faults"), (7, "response_rate_limit")],
        &[8, 9, 10, 11, 12, 13, 14, 15, 16],
    );
    declared::<p::HttpProtocolOptions>(&[(6, "http_filters")], &[], &[]);
    declared::<p::Listener>(
        &[(36, "fcds_config")],
        &[
            (5, "per_connection_buffer_limit_bytes"),
            (6, "metadata"),
            (7, "deprecated_v1"),
            (8, "drain_type"),
            (10, "transparent"),
            (11, "freebind"),
            (12, "tcp_fast_open_queue_length"),
            (13, "socket_options"),
            (15, "listener_filters_timeout"),
            (17, "continue_on_listener_filters_timeout"),
            (18, "udp_listener_config"),
            (19, "api_listener"),
            (21, "reuse_port"),
            (24, "tcp_backlog_size"),
            (28, "stat_prefix"),
            (29, "enable_reuse_port"),
            (30, "enable_mptcp"),
            (31, "ignore_global_conn_limit"),
            (33, "additional_addresses"),
            (35, "bypass_overload_manager"),
            (37, "tcp_keepalive"),
            (38, "per_connection_buffer_high_watermark_timeout"),
        ],
        &[],
    );
    declared::<p::ListenerFilter>(&[(5, "config_discovery")], &[(4, "filter_disabled")], &[]);
    declared::<p::LocalityLbEndpoints>(&[], &[], &[3]);
    declared::<p::OutlierDetection>(
        &[],
        &[
            (14, "enforcing_consecutive_local_origin_failure"),
            (15, "enforcing_local_origin_success_rate"),
        ],
        &[],
    );
    declared::<p::RedirectAction>(&[(9, "regex_rewrite"), (10, "path_rewrite")], &[], &[]);
    declared::<p::RegexMatcher>(&[], &[], &[1]);
    declared::<p::RetryPolicy>(&[], &[(4, "retry_priority"), (8, "retry_back_off")], &[]);
    declared::<p::Route>(
        &[(17, "filter_action")],
        &[
            (16, "per_request_buffer_limit_bytes"),
            (20, "request_body_buffer_limit"),
        ],
        &[15, 19],
    );
    declared::<p::RouteAction>(
        &[
            (4, "metadata_match"),
            (26, "internal_redirect_action"),
            (29, "host_rewrite_header"),
            (34, "internal_redirect_policy"),
            (35, "host_rewrite_path_regex"),
            (37, "cluster_specifier_plugin"),
            (39, "inline_cluster_specifier_plugin"),
            (41, "path_rewrite_policy"),
            (44, "host_rewrite"),
            (45, "path_rewrite"),
        ],
        &[
            (7, "auto_host_rewrite"),
            (11, "priority"),
            (13, "rate_limits"),
            (14, "include_vh_rate_limits"),
            (27, "hedge_policy"),
            (28, "grpc_timeout_offset"),
            (33, "retry_policy_typed_config"),
            (40, "early_data_policy"),
            (42, "flush_timeout"),
        ],
        &[31],
    );
    declared::<p::RouteConfiguration>(
        &[
            (3, "internal_only_headers"),
            (9, "vhds"),
            (15, "ignore_path_parameters_in_path_matching"),
            (16, "typed_per_filter_config"),
            (18, "vhost_header"),
        ],
        &[
            (10, "most_specific_header_mutations_wins"),
            (12, "cluster_specifier_plugins"),
            (13, "request_mirror_policies"),
        ],
        &[17],
    );
    declared::<p::RuntimeFractionalPercent>(&[], &[(2, "runtime_key")], &[]);
    declared::<p::Secret>(
        &[(3, "session_ticket_keys"), (5, "generic_secret")],
        &[],
        &[],
    );
    declared::<p::SetCurrentClientCertDetails>(&[], &[(7, "format")], &[]);
    declared::<p::SubjectAltNameMatcher>(&[(3, "oid")], &[], &[]);
    declared::<p::TcpProxy>(
        &[(9, "metadata_match"), (19, "proxy_protocol_tlvs")],
        &[
            (3, "downstream_idle_timeout"),
            (4, "upstream_idle_timeout"),
            (7, "max_connect_attempts"),
            (11, "hash_policy"),
            (13, "max_downstream_connection_duration"),
            (14, "on_demand"),
            (15, "access_log_flush_interval"),
            (16, "flush_access_log_on_connected"),
            (17, "access_log_options"),
            (18, "backoff_options"),
            (20, "max_downstream_connection_duration_jitter_percentage"),
            (21, "upstream_connect_mode"),
            (22, "max_early_data_bytes"),
            (23, "proxy_protocol_tlv_merge_policy"),
            (24, "check_drain_close"),
        ],
        &[],
    );
    declared::<p::TlsCertificate>(
        &[(3, "password"), (6, "private_key_provider"), (8, "pkcs12")],
        &[
            (4, "ocsp_staple"),
            (5, "signed_certificate_timestamp"),
            (7, "watched_directory"),
        ],
        &[],
    );
    declared::<p::TlsParameters>(&[(6, "compliance_policies")], &[], &[]);
    declared::<p::UpstreamFilter>(&[(3, "config_discovery")], &[], &[]);
    declared::<p::UpstreamHttpProtocolOptions>(&[(3, "override_auto_sni_header")], &[], &[]);
    declared::<p::UpstreamTlsContext>(
        &[(6, "auto_host_sni")],
        &[
            (3, "allow_renegotiation"),
            (4, "max_session_keys"),
            (5, "enforce_rsa_key_usage"),
        ],
        &[],
    );
    declared::<p::VirtualHost>(
        &[(21, "matcher")],
        &[
            (6, "rate_limits"),
            (17, "hedge_policy"),
            (18, "per_request_buffer_limit_bytes"),
            (20, "retry_policy_typed_config"),
            (22, "request_mirror_policies"),
            (25, "request_body_buffer_limit"),
        ],
        &[5, 19, 23, 24],
    );
    declared::<p::WasmPluginConfig>(
        &[],
        &[(8, "reload_config"), (9, "allow_on_headers_stop_iteration")],
        &[],
    );
    declared::<p::WasmVmConfig>(
        &[(6, "nack_on_code_cache_miss")],
        &[(5, "allow_precompiled")],
        &[],
    );
    declared::<p::WdsWorkload>(
        &[],
        &[
            (4, "network"),
            (5, "tunnel_protocol"),
            (8, "waypoint"),
            (9, "node"),
            (12, "workload_type"),
            (14, "native_tunnel"),
            (16, "authorization_policies"),
            (17, "status"),
            (19, "network_gateway"),
            (21, "hostname"),
            (22, "services"),
            (23, "application_tunnel"),
            (24, "locality"),
            (25, "network_mode"),
            (26, "extensions"),
            (27, "capacity"),
        ],
        &[],
    );
    declared::<p::WeightedCluster>(&[], &[(4, "header_name"), (5, "use_hash_policy")], &[2]);
    declared::<p::hash_policy::Cookie>(&[], &[(2, "ttl"), (3, "path"), (4, "attributes")], &[]);
    declared::<p::tcp_proxy::ClusterWeight>(&[(3, "metadata_match")], &[], &[]);
    declared::<p::tcp_proxy::TunnelingConfig>(
        &[],
        &[
            (4, "propagate_response_headers"),
            (5, "post_path"),
            (6, "propagate_response_trailers"),
            (7, "request_id_extension"),
            (8, "request_id_header"),
            (9, "request_id_metadata_key"),
            (10, "formatters"),
        ],
        &[],
    );
    declared::<r::FilterStateMatcher>(&[(3, "address_match")], &[], &[]);
    declared_close::<r::Permission>(&[(13, "uri_template"), (14, "sourced_metadata")]);
    declared::<r::Policy>(&[(5, "cel_config")], &[], &[]);
    declared_close::<r::Principal>(&[(13, "sourced_metadata"), (14, "custom")]);
    declared::<r::Rbac>(&[], &[(3, "audit_logging_options")], &[]);
    declared::<r::RbacFilterHttp>(
        &[],
        &[(5, "shadow_matcher"), (7, "track_per_rule_stats")],
        &[6],
    );
    declared::<r::RbacFilterNetwork>(
        &[(4, "enforcement_type")],
        &[(7, "shadow_matcher"), (8, "delay_deny")],
        &[],
    );
    declared::<j::JwtAuthentication>(
        &[(3, "filter_state_rules")],
        &[(6, "strip_failure_response")],
        &[7],
    );
    declared::<j::JwtProviderProto>(
        &[(19, "subjects"), (21, "max_lifetime")],
        &[
            (14, "header_in_metadata"),
            (16, "failed_status_in_metadata"),
        ],
        &[12],
    );
    declared::<t::CustomTag>(&[], &[(3, "environment"), (6, "value")], &[]);
    declared::<t::HcmTracingFull>(
        &[],
        &[
            (7, "max_path_tag_length"),
            (10, "spawn_upstream_span"),
            (13, "no_context_propagation"),
        ],
        &[],
    );
    declared::<t::ZipkinConfig>(
        &[],
        &[(4, "shared_span_context"), (8, "trace_context_option")],
        &[],
    );
}

/// F-431: `require_sni` は `false`（veil の動き。proto3 の符号化では空の `BoolValue`）なら指摘せず、`true` は断る側
#[test]
fn f431_require_sni_is_refused_only_when_set() {
    use crate::mesh::xds::proto::DownstreamTlsContext as D;
    assert_eq!(found::<D>(&len(3, b"")), Vec::<String>::new());
    assert_eq!(
        found::<D>(&len(3, &int(1, 1))),
        ["R DownstreamTlsContext.require_sni (3)"]
    );
}

/// F-431: enum を読む int32 は、定義に無い値を指摘する
#[test]
fn f431_enums_read_as_int32_report_unknown_values() {
    use crate::mesh::xds::proto as p;
    let count = |l: Vec<String>| l.len();
    assert_eq!(count(found::<p::Cluster>(&int(2, 4))), 0);
    assert_eq!(count(found::<p::Cluster>(&int(2, 5))), 1);
    assert_eq!(count(found::<p::VirtualHost>(&int(4, 2))), 0);
    assert_eq!(count(found::<p::VirtualHost>(&int(4, 3))), 1);
    assert_eq!(count(found::<p::SubjectAltNameMatcher>(&int(1, 5))), 0);
    assert_eq!(count(found::<p::SubjectAltNameMatcher>(&int(1, 6))), 1);
    assert_eq!(count(found::<p::Duration>(&int(2, 999_999_999))), 0);
}
