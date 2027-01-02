/// Dictionary-based Kana to Kanji conversion
///
/// Fast lookup (< 1ms) handling 70-80% of common conversions.
/// Uses trie-based data structure for efficient prefix matching.
/// Includes word segmentation via dynamic programming (minimum-cost path).

mod builtin_dict;
mod connection_cost;
mod trie;

use connection_cost::CONNECTION_COST;

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use trie::Trie;

use crate::core::chars::{contains_kanji, is_kanji, is_katakana};
use crate::core::store::DictStore;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DictionaryEntry {
    /// Reading in hiragana
    pub reading: String,
    /// Surface form (kanji/mixed)
    pub surface: String,
    /// Part of speech
    pub pos: PartOfSpeech,
    /// Frequency score (higher = more common)
    pub frequency: u32,
}

/// Frequency given to a word the user registers from either frontend's
/// register dialog: high enough to rank above most built-in homographs.
pub const USER_WORD_FREQUENCY: u32 = 8000;

impl DictionaryEntry {
    /// A word registered by the user (IBus menu or Fcitx5 dialog). The
    /// dialogs take no part of speech, so it is stored as a Noun.
    pub fn user_word(reading: impl Into<String>, surface: impl Into<String>) -> Self {
        Self {
            reading: reading.into(),
            surface: surface.into(),
            pos: PartOfSpeech::Noun,
            frequency: USER_WORD_FREQUENCY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PartOfSpeech {
    Noun,
    Verb,
    Adjective,
    Adverb,
    Particle,
    Auxiliary,
    Conjunction,
    Interjection,
    Prefix,
    Suffix,
    Other,
}

impl PartOfSpeech {
    pub const COUNT: usize = 11;

    pub const fn idx(self) -> usize {
        match self {
            PartOfSpeech::Noun => 0,
            PartOfSpeech::Verb => 1,
            PartOfSpeech::Adjective => 2,
            PartOfSpeech::Adverb => 3,
            PartOfSpeech::Particle => 4,
            PartOfSpeech::Auxiliary => 5,
            PartOfSpeech::Conjunction => 6,
            PartOfSpeech::Interjection => 7,
            PartOfSpeech::Prefix => 8,
            PartOfSpeech::Suffix => 9,
            PartOfSpeech::Other => 10,
        }
    }
}

/// Bigram connection cost lookup. Returns 0.0 at sentence start (prev=None).
///
/// Exposed publicly so downstream scorers (e.g. the engine's segmentation
/// filter heuristic) can score candidate segmentations on the same CONN
/// scale the DP optimizes against, keeping the two stages consistent.
pub fn connection_cost(prev: Option<PartOfSpeech>, cur: PartOfSpeech) -> f64 {
    match prev {
        None => 0.0,
        Some(p) => CONNECTION_COST[p.idx()][cur.idx()],
    }
}

/// Index -> PartOfSpeech reverse lookup, used in segmentation DP reconstruction.
const POS_BY_IDX: [PartOfSpeech; PartOfSpeech::COUNT] = [
    PartOfSpeech::Noun,
    PartOfSpeech::Verb,
    PartOfSpeech::Adjective,
    PartOfSpeech::Adverb,
    PartOfSpeech::Particle,
    PartOfSpeech::Auxiliary,
    PartOfSpeech::Conjunction,
    PartOfSpeech::Interjection,
    PartOfSpeech::Prefix,
    PartOfSpeech::Suffix,
    PartOfSpeech::Other,
];

/// A segment produced by word segmentation
#[derive(Debug, Clone)]
pub struct Segment {
    /// Reading (kana substring)
    pub reading: String,
    /// Start position (char offset)
    pub start: usize,
    /// Length in characters
    pub len: usize,
    /// Candidate entries for this segment
    pub candidates: Vec<DictionaryEntry>,
}

/// Frequency overrides for the auto-generated IPADIC dictionary.
///
/// IPADIC's per-entry frequency does not reflect everyday *input* frequency:
/// many core everyday nouns are buried below rarer/abstract homophones (川 sat
/// at 1150, 海 at 1714; 道 < 未知, 目 < 眼, 髪 < 加味). For homophone groups with
/// a clear everyday default we raise that surface just above its group so it
/// wins the cold-start tie; the LLM rerank can still flip it from context.
///
/// Deliberately excluded: genuinely context-dependent pairs (雨/飴, 箸/橋,
/// 切る/着る, 石/医師/意思) — those are left to the LLM, never force-ordered here.
///
/// `(reading, surface, frequency)`. builtin_dict.rs is regenerated from IPADIC,
/// so corrections live here to survive regeneration.
const PRIORITY_OVERRIDES: &[(&str, &str, u32)] = &[
    ("みち", "道", 4100), // was 3786, below 未知 3957
    ("うみ", "海", 5700), // was 1714, below 生み 5576 / 膿 / 産み
    ("め", "目", 5500),   // was 3921, below 眼 5460 / 海布
    ("かわ", "川", 3900), // was 1150, below 皮 3755
    ("かみ", "髪", 4000), // was 3300, below 加味 3609
    ("かみ", "神", 3800), // was 3065, below 加味 3609 (髪 > 神 kept)
    ("そら", "空", 5000), // was 2561, below そら Interjection 4288 — sky/blank
    ("やま", "山", 4500), // was 938, below 止ま 2394 (a verb inflection) — mountain
    ("みず", "水", 4200), // was 2615, below 瑞 3948 (rare "auspicious") — water
    ("りょうり", "料理", 4400), // was 3968, below 良吏 4296 (rare "good official")
    ("かぎ", "鍵", 4200),       // was 4119, below 鈎 4124 (rare "hook/gaff")
    ("ひと", "人", 4100), // was 2882, below 匪徒/費途 3982 (rare "bandit"/"expense")
    ("こと", "事", 4700), // was 1188, buried under 古都 4603/糊塗/殊/琴 (ancient capital etc.)
    ("じしょ", "辞書", 4700), // was 4465, below 字書 4594 (rare/archaic "character dictionary")
    // つぎは: two stacked homophone problems. The 3-char Noun 継歯/継端 (4378, an
    // archaic dental-prosthesis term) wins as one word over つぎ+は, and even when
    // split, 継ぎ (3957) outranks 次 (3508). Raise 次 above 継ぎ AND demote the rare
    // 継歯/継端 so 「つぎは」→ 次(Noun)+は(Particle) (next/next time).
    ("つぎ", "次", 4400),    // was 3508, below 継ぎ 3957
    ("つぎは", "継歯", 1500), // was 4378, archaic; was beating the 次+は split as one word
    ("つぎは", "継端", 1500), // was 4378, archaic; same
    ("とうこう", "投稿", 4600), // was 4436, below 登校 4442 / 陶工 4440 (SNS投稿 is the everyday default)
    // おねがい was 3459, so おねがいします mis-segmented as 尾根(おね 4435)+害します
    // (がいします Verb 5772, a 5-char length bonus). Raising お願い fixes the whole
    // family (お願いします / お願いする / お願いいたします).
    ("おねがい", "お願い", 5800), // was 3459, below 尾根 4435 once します pulls in 害します
    // する: the everyday verb should default to hiragana, not the slangy カタカナ
    // スる. スる (ス + hiragana る) is mixed-kana, so it dodges the all-katakana
    // demotion in surface_adjustment and its IPADIC freq 6520 wins. Demote スる and
    // lift the plain する above the 摺る/擦る group.
    ("する", "スる", 800),  // was 6520, slangy katakana stylization
    ("する", "する", 2800), // was 1306, below 摺る/擦る 2632
    ("ところ", "所", 4200), // was 1685, below 野老 3755 (rare plant/surname) / 処 2978
    // しよう: 至要 (4-5 stroke Chinese-style compound "extremely important", archaic)
    // beats the everyday 使用 in IPADIC by raw freq (5294 vs 4645). The rank shows up
    // as-is on lone しよう and, worse, propagates through the Noun+Suffix Cartesian
    // for しようふか (all products collapse to freq 2473 = 不可 Suffix cap, so the
    // left order decides top-1 → 至要不可 instead of 使用不可).
    ("しよう", "使用", 5500), // was 4645, below 至要 5294 (archaic literary)
    // 書き (連用/compound tail: 下書き, 落書き) is far more common as input than
    // 餓鬼; IPADIC buried it (Suffix 3635 < 餓鬼 4353), so がき defaulted to 餓鬼
    // and, worse, its Noun POS suppressed the Noun+Suffix compound merge.
    ("がき", "書き", 4400), // was 3635, below 餓鬼 4353
    // Verbs: the everyday default buried below rare/literary kanji variants.
    // Same exclusion rule — context-dependent verbs (着る/切る, 図る/測る,
    // 上る/登る, 治す/直す, 帰る/変える) are left to the LLM.
    ("みる", "見る", 4200),     // was 2999, below 海松/水松 4120 (seaweed nouns)
    // For the four families below, load_builtin propagates the freq to every
    // inflection whose reading starts with the stem and whose surface starts
    // with the kanji stem. Compound generation gives rare-kanji rivals like
    // 祷った / 游いだ / 綴じた / 捜します a ~5700 boosted freq, so the
    // elevation must sit above 5700 to keep the canonical kanji surface top.
    ("いのる", "祈る", 5800),   // was 2678; base competitor 祷る 2850, inflection 祷った 5700
    ("およぐ", "泳ぐ", 5800),   // was 2770; base competitor 游ぐ 2850, inflection 游いだ 5700
    ("とじる", "閉じる", 5800), // was 2845; base competitor 綴じる 2850, inflection 綴じた 5696
    // つくる family is the one PRIORITY_OVERRIDES verb whose hiragana inflections
    // are boosted well above the base (つくりました reaches 11444 in IPADIC), so
    // the elevation propagated to 作った / 作りました / 作られる needs a much
    // higher ceiling than the other families. Load-time propagation (see
    // load_builtin) applies this same freq to every inflection whose reading
    // starts with "つく" and whose surface starts with "作".
    ("つくる", "作る", 12000),  // was 2449 / bumped past hiragana つくりました 11444
    ("あう", "会う", 2850),     // was 2743, below 遭う/遇う 2768
    ("さがす", "探す", 5800),   // was 2817; base competitor 捜す 2850, inflection 捜します 5666
    // 再 Prefix (4213) is buried under 際 Noun (4950) as the dominant surface
    // for reading さい, so probe_2piece_alternatives puts 際+確認 above 再+
    // 確認 despite 際確認 being a nonsense compound. Lift 再 above 際 for
    // the Prefix path only — the Noun ranking (際 top when さい stands
    // alone) is left untouched.
    ("さい", "再", 5000),       // was 4213 (Prefix); bumps above 際 Noun 4950
    // します family — IPADIC ships these as Verb 7000, which is only just
    // above し(Noun 5002)+ます(Aux 6248) split cost. Once the user has
    // learned ます|ます (score 0.228 → boost 2.28) the split cost falls by
    // ~2, edging out します and turning お願いします into お願い+し+ます —
    // then the affix-compound merge picks up お願い+し as Noun+Suffix and
    // top surface becomes お願い市. Raise the whole family so the single
    // unit stays comfortably below the boosted split.
    ("します", "します", 9500),
    ("しました", "しました", 9500),
    ("しません", "しません", 9000),
    ("しましょう", "しましょう", 9000),
    // Stem+Particle homographs. IPADIC ships several 2/3-char Nouns whose
    // reading is exactly `<content stem> + <strong particle>` (きょうは→
    // 教派, かれは→枯れ葉, そらに→空似, …). The DP prefers those 1-word
    // entries over the Noun+Particle split by a hair (segment_cost -32.5
    // vs -31.8 for きょうは), so 「きょうは」 conversion resurfaces as
    // "教派" instead of "今日は". Demote the archaic / niche readings
    // below 3000 so the everyday N+P parse wins; the compound entry
    // remains reachable if the user actually types towards it. Same
    // shape as the existing つぎは→継歯 demotion (2026-05 fix).
    ("きょうは", "教派", 2500),       // religious sect; 今日+は is the default
    ("きょうが", "恭賀", 2500),       // formal congratulations; 今日+が default
    ("かれは", "枯れ葉", 2500),       // dead-leaves noun; 彼+は default
    ("かれは", "枯葉", 2500),         // alt surface for the same
    // These are 3-char readings; the DP's char_len multiplier keeps the
    // 1-seg entry ahead of そら+に / やま+が until freq < ~2260, so
    // demote further than the 2-char cases above.
    ("そらに", "空似", 1500),         // coincidental resemblance; 空+に default
    ("そらに", "そら似", 1500),       // alt surface
    ("そらで", "空手", 1500),         // からて reading (karate) is untouched
    ("やまが", "山家", 1500),         // mountain-dweller archaic; 山+が default
    // "これ" as 之 is a legitimate archaic reading, but Cartesian
    // product for compounds like これが / これは pulled 之が / 之は
    // into rank-2. Demoting 之 below the take_top cutoff keeps the
    // compound clean while the standalone 之 candidate (which the user
    // has to cycle to) stays intact through the Noun+Particle
    // compound-candidate limit.
    ("これ", "之", 2500),             // was 6273; archaic possessive form
    // 公司 is the Chinese word for "company" — rare in Japanese input, yet
    // IPADIC ranks it top for こうし (6037) above 行使 / 講師 / 格子. Together
    // with the cheap Prefix→Noun bigram it made とうこうし parse as 当+公司
    // and surface 塔公司 instead of 投稿+し.
    ("こうし", "公司", 3000),         // was 6037
    // 助動詞 よう (ようだ / ような / ように / ようです) is written in
    // hiragana in modern Japanese, but IPADIC ranks the Noun 様 (4950) over
    // hiragana よう (3789), so ようなきがします came out as 様な気がします.
    ("よう", "よう", 5000),           // was 3789 (Adverb) / 2787 (Interjection)
    // ほそく: 捕そく/捕捉/歩測/補足 all tie at 4588 and the mixed-script
    // 捕そく came first. 補足 is the everyday word (補足説明).
    ("ほそく", "補足", 4600),
    // あつい: 篤い (5304) sat above 暑い (5302). Also lifts the generated
    // 暑く/暑さ via load_i_adjective_renyou_forms.
    ("あつい", "暑い", 5400),
    // ながい: 永い (5232) sat above the everyday 長い (3962).
    ("ながい", "長い", 5400),
    // みせ: 店 (2403) was buried under 見世 (4420), so ちかくのみせ lost
    // the み to のみ and came out 近くのみ畝.
    ("みせ", "店", 4500),
    // こうえん: 公園 (4447) sat below 高遠/宏遠 (5165/5153).
    ("こうえん", "公園", 5200),
    // はなし: the everyday noun 話 (2193) was buried under 噺 (4403, rakugo)
    // and 話し (4228). Installed builds only got 長い話 through learning.
    ("はなし", "話", 4500),
    // らくご: 落語 (4378) sat below the 落ご/落伍/落後 tie (4426).
    ("らくご", "落語", 4500),
    // どうさ: 動作 (4484) sat below 同左 (4859, the "same as left" table mark).
    ("どうさ", "動作", 4900),
    // 咲く family: IPADIC ranks 咲く (1554) under 柵/索/割く/裂く and 咲いた
    // (3698) under 裂いた/割いた, while the rare 4-char 花笠 (4145) earns the
    // DP's long-word bonus — はながさく came out 花笠+苦 instead of
    // 花+が+咲く.
    ("さく", "咲く", 3300),           // was 1554; kept below 柵 (3372) so さくを stays 柵を
    ("さいた", "咲いた", 4100),
    ("さいて", "咲いて", 4100),
    ("さいている", "咲いている", 4100),
    ("さいています", "咲いています", 4100),
    ("さいていた", "咲いていた", 4100),
    ("さいていない", "咲いていない", 4100),
    ("さきます", "咲きます", 5800),
    ("はながさ", "花笠", 3000),       // was 4145
    // 否定の助動詞 ない is written in hiragana, but IPADIC tops the ない
    // family with 無 surfaces (無けれ Aux 6479, 無い Aux 5110, 無かった
    // 9876), so いなければ / しなければ came out い無ければ / し無ければ.
    // 無い stays reachable as a candidate (お金が無い).
    ("なけれ", "なけれ", 6600),       // was 5955 (Adj) / 4911 (Aux)
    ("ない", "ない", 5300),           // was 4847 (Adj) / 2577 (Aux)
    ("なかった", "なかった", 9900),   // was 9774, below 無かった 9876
    // ます forms that seed the generated 〜たい family
    // (load_verb_desiderative_forms): 生きます (9162) outranked 行きます
    // (8100), 遭/遇います (5086) outranked 会います (5046), and 欠きます
    // (3944) outranked 書きます (3868), so いきたい / あいたい / かきたい
    // came out 生きたい / 遭いたい / 欠きたい.
    ("いきます", "行きます", 9300),
    ("あいます", "会います", 5100),
    ("かきます", "書きます", 4000),   // was 3868, below 欠きます 3944
];

/// Readings whose kana PRIORITY_OVERRIDES target a function word (助動詞 よう /
/// ない). IPADIC also lists a Verb with the same kana (よう = 酔う, なけれ =
/// 泣けれ…); the override must skip those or they become cheap verb 連体形
/// heads (よう+鳴き for ようなきがします).
const FUNCTION_WORD_OVERRIDE_READINGS: &[&str] = &["よう", "ない", "なけれ", "なかった"];

/// Hiragana-only サ変 する conjugation pieces registered as Verb entries
/// (see `load_symbol_entries`). `(reading, frequency)`.
const SAHEN_SURU_ENTRIES: &[(&str, u32)] = &[
    ("し", 6000),
    ("して", 9000),
    ("した", 9000),
    ("したら", 9000),
    ("しても", 9000),
    ("してる", 8500),
];

/// Readings that, as a Verb directly after a Noun, are the サ変 する
/// continuation of a サ変名詞 (投稿+し, 確認+して, 勉強+します).
fn is_sahen_suru_reading(reading: &str) -> bool {
    SAHEN_SURU_ENTRIES.iter().any(|&(r, _)| r == reading)
        || matches!(
            reading,
            "する" | "します" | "しました" | "しません" | "しましょう"
                | "している" | "しています" | "していた" | "していない"
        )
}

/// Connection cost for Noun → サ変 する piece. IPADIC's generic Noun→Verb
/// bigram (5.351) treats 投稿+し like an arbitrary noun followed by an
/// arbitrary verb, which let 2+2 splits such as とう+こうし (塔公司) or
/// とう+こうした outbid とうこう+し / とうこう+した. サ変名詞+する is the
/// single most common Noun→Verb pattern, so score it as a bound attachment
/// (2.5, the same value the table uses for Noun→Suffix).
const NOUN_TO_SAHEN_SURU_CONN: f64 = 2.5;

/// Connection cost for an い-adjective 連用形 (~く) followed by a Noun.
///
/// The Adj→Noun matrix cell is overridden to a cheap 2.0 for 連体形
/// (細い説明 / 強い風), but the DP's POS slot can't tell 細い from 細く.
/// A 連用形 modifies a predicate, never a noun, so 細く+説明 is a 係り受け
/// violation — without this, ほそくせつめい parses as 細く+説明 instead of
/// 補足+説明 once 細く is in the dictionary. Kept below the hard-unknown
/// range so adverbial 早く+家に帰る style sentences still parse when no
/// competing reading exists.
const ADJ_RENYOU_TO_NOUN_CONN: f64 = 7.0;

/// Connection cost for 連体化 の followed by a Noun.
///
/// All particles share one POS slot, whose →Noun cell (3.5) is tuned for
/// 格助詞/副助詞. But の exists to attach to a following noun (IPADIC's
/// 連体化 row is far cheaper than 副助詞's), so ちかく+の+みせ (近くの店)
/// lost to ちかく+のみ+せ (近くのみ畝) by under one point.
const NO_TO_NOUN_CONN: f64 = 2.0;

/// Connection cost for a Prefix followed by anything other than a
/// Noun / Suffix / Prefix. A prefix (未 / 故 / 異 …) only attaches to a
/// noun, but the matrix's Pref→Adj/Aux cells (4.1 / 5.6) were cheap enough
/// that み+なけれ+ば parsed as 未+なければ instead of 見+なければ.
const PREFIX_TO_NON_NOUN_CONN: f64 = 8.0;

/// Connection cost for a Verb in 連体形 (dictionary form / past: なる・行く・
/// 食べた) followed by a Noun. The matrix's Verb→Noun cell (6.985) reflects
/// 連用形 and made 連体修飾 — one of the commonest patterns, なること /
/// 行くこと / 食べた人 — lose to noun compounds: になることを came out
/// に+鳴子+と+を, いくことを came out イク子と+を.
const VERB_RENTAI_TO_NOUN_CONN: f64 = 2.5;

pub struct Dictionary {
    entries: Vec<DictionaryEntry>,
    trie: Trie,
    /// Index of the first user-added entry (all entries before this are builtin)
    user_start: usize,
    /// Optional persistent store. When attached, mutations to the user
    /// portion of the dictionary are written through to SQLite.
    store: Option<Arc<DictStore>>,
    /// True once `finalize_sort` has been called. `add_entry` skips its
    /// per-node re-sort until this flips, so bulk load stays O(N) instead
    /// of the O(N²) it would be if every insertion re-sorted.
    sorted: bool,
}

/// Slots per DP position: one per part of speech.
const POS_COUNT: usize = PartOfSpeech::COUNT;
/// Cost of a DP slot that has not been reached.
const DP_INF: f64 = 1e18;

/// `back[i][pos]` = (start of the segment ending at `i` as `pos`, the POS
/// slot it continued from).
type DpBackPointers = Vec<[Option<(usize, usize)>; POS_COUNT]>;

/// Per-prefix data for one DP position (see `Dictionary::dp_prefix_infos`).
struct DpPrefixInfo {
    len: usize,
    best_freq_by_pos: [u32; POS_COUNT],
    boost: f64,
    sahen_suru: bool,
}

/// What the DP knows about the segment before the one being scored.
struct DpPrevious {
    /// `None` at the start of the sentence.
    pos: Option<PartOfSpeech>,
    /// An Adjective segment ending in く is the 連用形 (鈍く / 細く).
    is_adj_renyou: bool,
    /// A Particle segment ending in の is 連体化 の (or ending in it).
    is_no: bool,
    /// A Verb segment ending in a う段 kana (base form) or た/だ (past) is in
    /// 連体形 position and can modify a noun.
    is_verb_rentai: bool,
}

impl DpPrevious {
    fn sentence_start() -> Self {
        Self { pos: None, is_adj_renyou: false, is_no: false, is_verb_rentai: false }
    }

    fn new(pos: PartOfSpeech, last_char: char) -> Self {
        Self {
            pos: Some(pos),
            is_adj_renyou: pos == PartOfSpeech::Adjective && last_char == 'く',
            is_no: pos == PartOfSpeech::Particle && last_char == 'の',
            is_verb_rentai: pos == PartOfSpeech::Verb
                && (VERB_BASE_KANA.contains(&last_char) || matches!(last_char, 'た' | 'だ')),
        }
    }

    /// Connection cost from this segment to one of `cur_pos`, with the
    /// grammatical exceptions the bigram table can't express.
    fn connection_to(&self, cur_pos: PartOfSpeech, sahen_suru: bool) -> f64 {
        if sahen_suru && cur_pos == PartOfSpeech::Verb && self.pos == Some(PartOfSpeech::Noun) {
            NOUN_TO_SAHEN_SURU_CONN
        } else if self.is_adj_renyou && cur_pos == PartOfSpeech::Noun {
            ADJ_RENYOU_TO_NOUN_CONN
        } else if self.is_no && cur_pos == PartOfSpeech::Noun {
            NO_TO_NOUN_CONN
        } else if self.is_verb_rentai && cur_pos == PartOfSpeech::Noun {
            VERB_RENTAI_TO_NOUN_CONN
        } else if self.pos == Some(PartOfSpeech::Prefix)
            && !matches!(
                cur_pos,
                PartOfSpeech::Noun | PartOfSpeech::Suffix | PartOfSpeech::Prefix
            )
        {
            PREFIX_TO_NON_NOUN_CONN
        } else {
            connection_cost(self.pos, cur_pos)
        }
    }
}

/// Walk the DP back-pointers from the cheapest final slot and return the
/// segments as (start, end, POS the DP chose) in input order. A position
/// with no back-pointer becomes a 1-char segment with no POS.
fn dp_backtrack(
    best_cost: &[[f64; POS_COUNT]],
    back: &DpBackPointers,
) -> Vec<(usize, usize, Option<PartOfSpeech>)> {
    let n = best_cost.len() - 1;
    // Pick the min-cost terminal slot at position n
    let mut final_p = 0;
    let mut final_cost = DP_INF;
    for p in 0..POS_COUNT {
        if best_cost[n][p] < final_cost {
            final_cost = best_cost[n][p];
            final_p = p;
        }
    }

    let mut boundaries = Vec::new();
    let mut cur_idx = n;
    let mut cur_p = final_p;
    while cur_idx > 0 {
        if let Some((start, prev_p)) = back[cur_idx][cur_p] {
            boundaries.push((start, cur_idx, Some(POS_BY_IDX[cur_p])));
            cur_idx = start;
            cur_p = prev_p;
        } else {
            boundaries.push((cur_idx - 1, cur_idx, None));
            cur_idx -= 1;
        }
    }
    boundaries.reverse();
    boundaries
}

impl Dictionary {
    /// Create a new dictionary pre-loaded with the built-in word set.
    pub fn new() -> Self {
        let mut dict = Self {
            entries: Vec::new(),
            trie: Trie::new(),
            user_start: 0,
            store: None,
            sorted: false,
        };
        dict.load_builtin();
        dict.user_start = dict.entries.len();
        dict.finalize_sort();
        dict
    }

    /// Sort every trie posting list by descending frequency so that
    /// `lookup` / `prefix_lookup` / `common_prefix_search` can hand back
    /// pre-ordered results directly. Runtime insertions call
    /// [`Trie::resort_node`] on just the affected reading.
    fn finalize_sort(&mut self) {
        let freqs: Vec<u32> = self.entries.iter().map(|e| e.frequency).collect();
        self.trie.sort_by_freq(&freqs);
        self.sorted = true;
    }

    /// Attach a persistent store. Subsequent calls to
    /// `sync_user_entries_to_store` write the user portion through to it.
    pub fn attach_store(&mut self, store: Arc<DictStore>) {
        self.store = Some(store);
    }

    /// Load all user entries from the attached store and add them to
    /// the in-memory dictionary. Returns the number of entries loaded.
    /// No-op when no store is attached.
    pub fn load_from_store(&mut self) -> io::Result<usize> {
        let store = match &self.store {
            Some(s) => s.clone(),
            None => return Ok(0),
        };
        let entries = store.load_user_entries()?;
        let count = entries.len();
        for entry in entries {
            self.add_entry(entry);
        }
        Ok(count)
    }

    /// Persist the current user portion of the dictionary to the store.
    /// Replaces all rows in user_entries in a single transaction.
    /// No-op when no store is attached.
    ///
    /// **Prefer the row-level `*_and_persist` methods for mutations
    /// (add / delete / update / import).** This whole-table replace is a
    /// multi-process data-loss vector: each process loads user_entries
    /// once at startup, and a subsequent replace_all here writes THIS
    /// process's stale snapshot back to the DB, wiping any row the
    /// other frontend (IBus vs Fcitx5) added since our startup. See
    /// Devin PR #3 #2. Kept for the few callers that legitimately want
    /// snapshot semantics (Import of a whole file with intent to
    /// overwrite, tests) — no current path should rely on it for
    /// individual edits.
    pub fn sync_user_entries_to_store(&self) -> io::Result<()> {
        let store = match &self.store {
            Some(s) => s,
            None => return Ok(()),
        };
        store.replace_all_user_entries(&self.entries[self.user_start..])
    }

    /// Add a user entry to memory AND, if a store is attached, upsert
    /// the single row to the DB. Unlike `sync_user_entries_to_store`,
    /// this does NOT replace the whole `user_entries` table, so rows
    /// the other frontend added since our startup are preserved
    /// (Devin PR #3 #2).
    ///
    /// When an entry with the same (reading, surface) is already in
    /// memory, the DB upsert still runs so frequency/POS on the row is
    /// refreshed, but the in-memory `entries` vec is NOT re-appended.
    /// The prior unconditional append made re-registering the same
    /// word show up twice in the dictionary-manager list until the
    /// daemon restarted (SQLite deduped, memory didn't — bug [6] in
    /// Fable-5 review 2026-08-31).
    pub fn add_user_entry_and_persist(&mut self, entry: DictionaryEntry) -> io::Result<()> {
        if let Some(store) = self.store.as_ref() {
            store.upsert_user_entry(&entry)?;
        }
        // Upsert into memory: append if new, else overwrite pos and
        // frequency on the existing row so memory stays in sync with
        // the DB (Devin PR #7 [D1]). Using `has_entry` here would
        // conflate a builtin collision with a user duplicate, silently
        // leaving the user without their own row for a word that
        // happens to share identity with a builtin — so gate on the
        // user portion only via `has_user_entry`. Trie posting-list
        // order tracks entry.frequency, so a frequency change also
        // needs a per-node resort or the ranking stays at the old value.
        let existing_idx = self.entries[self.user_start..]
            .iter()
            .position(|e| e.reading == entry.reading && e.surface == entry.surface)
            .map(|p| self.user_start + p);
        match existing_idx {
            Some(idx) => {
                let freq_changed = self.entries[idx].frequency != entry.frequency;
                let reading = self.entries[idx].reading.clone();
                self.entries[idx].pos = entry.pos;
                self.entries[idx].frequency = entry.frequency;
                if freq_changed && self.sorted {
                    let entries = &self.entries;
                    self.trie.resort_node(&reading, |i| entries[i].frequency);
                }
            }
            None => self.add_entry(entry),
        }
        Ok(())
    }

    /// Remove a user entry by (reading, surface) identity from memory
    /// AND, if a store is attached, DELETE the single row from the DB.
    /// Returns `Ok(true)` when a matching row was found and removed,
    /// `Ok(false)` when nothing matched, `Err` on DB failure.
    ///
    /// Uses `DictStore::remove_user_entry` so only the identified row
    /// is touched — other processes' concurrent additions survive.
    /// In-memory rebuild via `replace_user_entries` is O(n) in user
    /// portion, which is small.
    pub fn remove_user_entry_and_persist(
        &mut self,
        reading: &str,
        surface: &str,
    ) -> io::Result<bool> {
        let present = self.entries[self.user_start..]
            .iter()
            .any(|e| e.reading == reading && e.surface == surface);
        if !present {
            return Ok(false);
        }
        // DB first so a store failure aborts before we mutate memory.
        if let Some(store) = self.store.as_ref() {
            store.remove_user_entry(reading, surface)?;
        }
        let kept: Vec<DictionaryEntry> = self.entries[self.user_start..]
            .iter()
            .filter(|e| !(e.reading == reading && e.surface == surface))
            .cloned()
            .collect();
        self.replace_user_entries(kept);
        Ok(true)
    }

    /// Update a user entry identified by (old_reading, old_surface) to
    /// (new_reading, new_surface), preserving POS and frequency. Both
    /// memory and DB are updated by identity — no whole-table replace.
    /// Returns `Ok(true)` when the old row was found and updated,
    /// `Ok(false)` when nothing matched, `Err` on DB failure.
    pub fn update_user_entry_and_persist(
        &mut self,
        old_reading: &str,
        old_surface: &str,
        new_reading: &str,
        new_surface: &str,
    ) -> io::Result<bool> {
        let (pos, frequency) = match self
            .entries[self.user_start..]
            .iter()
            .find(|e| e.reading == old_reading && e.surface == old_surface)
        {
            Some(e) => (e.pos, e.frequency),
            None => return Ok(false),
        };
        let new_entry = DictionaryEntry {
            reading: new_reading.to_string(),
            surface: new_surface.to_string(),
            pos,
            frequency,
        };
        // DB: single-transaction DELETE-old + UPSERT-new (Devin PR #4
        // review #2). The prior pair of auto-committed statements
        // would leave the DB with neither row if the UPSERT failed
        // after a successful DELETE — the edited word vanished on
        // restart.
        if let Some(store) = self.store.as_ref() {
            store.update_user_entry_by_identity(old_reading, old_surface, &new_entry)?;
        }
        // Memory rebuild. Drop the old row, then reconcile against
        // any pre-existing row that already holds the new identity:
        //   - none present → append the new row.
        //   - present → overwrite pos/frequency on the pre-existing
        //     kept row with new_entry's values. `store.update_...`
        //     performed a DELETE-old + UPSERT-new, so the DB row is
        //     already at new_entry's metadata; silently dropping
        //     new_entry here would leave memory with the pre-existing
        //     kept row's stale pos/frequency (Devin PR #7 [D2]).
        // Prevents the two copies of the new identity the earlier fix
        // targeted, while keeping memory and SQLite in agreement on
        // metadata (bug [6] in Fable-5 review 2026-08-31 + [D2] on
        // top).
        let mut kept: Vec<DictionaryEntry> = self.entries[self.user_start..]
            .iter()
            .filter(|e| !(e.reading == old_reading && e.surface == old_surface))
            .cloned()
            .collect();
        let existing = kept.iter_mut().find(|e| {
            e.reading == new_entry.reading && e.surface == new_entry.surface
        });
        match existing {
            Some(row) => {
                row.pos = new_entry.pos;
                row.frequency = new_entry.frequency;
            }
            None => kept.push(new_entry),
        }
        self.replace_user_entries(kept);
        Ok(true)
    }

    /// Import from a JSON file. Each new (reading, surface) pair not
    /// already in memory is added to memory AND upserted to the DB
    /// row-by-row (no whole-table replace). Returns the count added.
    /// Duplicates in memory are skipped; the DB upsert overwrites an
    /// existing row's pos/frequency with the imported entry's values.
    pub fn import_and_persist(&mut self, path: &Path) -> io::Result<usize> {
        let entries = read_and_parse_dict(path)?;
        let mut added = 0;
        for entry in entries {
            if self.has_entry(&entry.reading, &entry.surface) {
                continue;
            }
            if let Some(store) = self.store.as_ref() {
                store.upsert_user_entry(&entry)?;
            }
            self.add_entry(entry);
            added += 1;
        }
        Ok(added)
    }

    /// Add a single entry. During bulk-load (before `finalize_sort`) this
    /// just appends — the trailing `finalize_sort` orders every posting
    /// list once. After finalization each add re-sorts only its own node
    /// so the pre-sort invariant relied on by `lookup` still holds.
    pub fn add_entry(&mut self, entry: DictionaryEntry) {
        let idx = self.entries.len();
        let reading = entry.reading.clone();
        self.entries.push(entry);
        self.trie.insert(&reading, idx);
        if self.sorted {
            let entries = &self.entries;
            self.trie.resort_node(&reading, |i| entries[i].frequency);
        }
    }

    /// Exact lookup: return all candidates for a reading, sorted by
    /// frequency (descending). Order comes from the pre-sorted trie
    /// posting list — no per-call sort.
    pub fn lookup(&self, reading: &str) -> Vec<&DictionaryEntry> {
        let indices = self.trie.exact_lookup(reading);
        indices.iter().map(|&i| &self.entries[i]).collect()
    }

    /// Common prefix search: find all dictionary words that are prefixes of `input`.
    /// Returns Vec of (char_length, entries) sorted by prefix length.
    pub fn common_prefix_search(&self, input: &str) -> Vec<(usize, Vec<&DictionaryEntry>)> {
        self.trie
            .common_prefix_search(input)
            .into_iter()
            .map(|(len, indices)| {
                let entries: Vec<&DictionaryEntry> =
                    indices.iter().map(|&i| &self.entries[i]).collect();
                (len, entries)
            })
            .collect()
    }

    /// Prefix lookup: return candidates for all readings starting with `prefix`.
    pub fn prefix_lookup(&self, prefix: &str) -> Vec<&DictionaryEntry> {
        let indices = self.trie.prefix_lookup(prefix);
        indices.iter().map(|&i| &self.entries[i]).collect()
    }

    /// Segment a kana string into words using minimum-cost dynamic programming.
    /// Returns the best segmentation as a Vec of Segments.
    pub fn segment(&self, input: &str) -> Vec<Segment> {
        self.segment_with_boost(input, |_, _| 0.0)
    }

    /// Segment with an optional cost-reduction callback.
    /// `boost_fn(reading, entries)` returns a bonus (>= 0.0) that reduces segment cost.
    pub fn segment_with_boost<F>(&self, input: &str, boost_fn: F) -> Vec<Segment>
    where
        F: Fn(&str, &[&DictionaryEntry]) -> f64,
    {
        let chars: Vec<char> = input.chars().collect();
        let n = chars.len();
        if n == 0 {
            return Vec::new();
        }

        // Pre-compute byte offsets for each char position to avoid String allocation in the loop
        let byte_offsets: Vec<usize> = input
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(input.len()))
            .collect();

        // 2D DP: best_cost[i][pos_idx] = minimum cost to reach char position i
        // with the last consumed segment having POS = pos_idx. This lets the
        // optimal path depend on (prev_pos, cur_pos) bigram transitions via
        // CONNECTION_COST.  back[i][pos_idx] = (start, prev_pos_idx at start).
        let mut best_cost = vec![[DP_INF; POS_COUNT]; n + 1];
        let mut back: DpBackPointers = vec![[None; POS_COUNT]; n + 1];

        // BOS sentinel: seed position 0 in the Other slot; the i==0 check
        // below skips connection_cost lookup so the slot identity doesn't matter.
        let bos_slot = PartOfSpeech::Other.idx();
        best_cost[0][bos_slot] = 0.0;

        for i in 0..n {
            let prefix_infos = self.dp_prefix_infos(input, &byte_offsets, i, &boost_fn);

            for prev_p in 0..POS_COUNT {
                let prev_cost = best_cost[i][prev_p];
                if prev_cost >= DP_INF {
                    continue;
                }
                let prev = if i == 0 {
                    DpPrevious::sentence_start()
                } else {
                    DpPrevious::new(POS_BY_IDX[prev_p], chars[i - 1])
                };

                for info in &prefix_infos {
                    for cur_p in 0..POS_COUNT {
                        let best_freq = info.best_freq_by_pos[cur_p];
                        if best_freq == 0 {
                            continue;
                        }
                        let conn = prev.connection_to(POS_BY_IDX[cur_p], info.sahen_suru);
                        let cost = segment_cost(info.len, best_freq) + conn - info.boost;
                        let total = prev_cost + cost;
                        if total < best_cost[i + info.len][cur_p] {
                            best_cost[i + info.len][cur_p] = total;
                            back[i + info.len][cur_p] = Some((i, prev_p));
                        }
                    }
                }

                // Fallback: single unknown character → land in the Other slot.
                // Costs more than any dictionary segment, so it is used only
                // where nothing in the dictionary covers the character.
                const UNKNOWN_CHAR_COST: f64 = 20.0;
                let unknown_conn = connection_cost(prev.pos, PartOfSpeech::Other);
                let unknown_cost = prev_cost + UNKNOWN_CHAR_COST + unknown_conn;
                let other_idx = PartOfSpeech::Other.idx();
                if unknown_cost < best_cost[i + 1][other_idx] {
                    best_cost[i + 1][other_idx] = unknown_cost;
                    back[i + 1][other_idx] = Some((i, prev_p));
                }
            }
        }

        let segments: Vec<Segment> = dp_backtrack(&best_cost, &back)
            .into_iter()
            .map(|(start, end, dp_pos)| self.dp_segment(&chars, start, end, dp_pos))
            .collect();

        let segments = self.split_particle_head_segments(segments);
        self.merge_affix_compounds(segments)
    }

    /// Per-prefix data for the DP at char position `i` that depends on
    /// (i, len) only — computed once per prefix instead of once per previous
    /// POS, so `boost_fn` and its allocations run once.
    fn dp_prefix_infos<F>(
        &self,
        input: &str,
        byte_offsets: &[usize],
        i: usize,
        boost_fn: &F,
    ) -> Vec<DpPrefixInfo>
    where
        F: Fn(&str, &[&DictionaryEntry]) -> f64,
    {
        let remaining = &input[byte_offsets[i]..];
        let prefixes = self.trie.common_prefix_search(remaining);
        // Longest dictionary word starting here. A learning boost on a
        // segment shorter than this would let a frequently-typed short word
        // (e.g. けん→件) fragment a longer compound it is a prefix of
        // (けんさく→検索 becoming 件＋柵). Suppress the boost in that case so
        // user learning can reorder candidates but never break a longer
        // dictionary word apart.
        let max_prefix_len = prefixes.iter().map(|(l, _)| *l).max().unwrap_or(0);

        prefixes
            .iter()
            .map(|&(len, indices)| {
                // Group candidates by POS; take the max-frequency entry per POS
                // so each POS transition is scored on its strongest candidate.
                let mut best_freq_by_pos = [0u32; POS_COUNT];
                for &idx in indices {
                    let e = &self.entries[idx];
                    let p = e.pos.idx();
                    if e.frequency > best_freq_by_pos[p] {
                        best_freq_by_pos[p] = e.frequency;
                    }
                }

                let reading = &input[byte_offsets[i]..byte_offsets[i + len]];
                let boost = if len < max_prefix_len {
                    0.0
                } else {
                    let entries: Vec<&DictionaryEntry> =
                        indices.iter().map(|&idx| &self.entries[idx]).collect();
                    boost_fn(reading, &entries)
                };
                let sahen_suru = is_sahen_suru_reading(reading);

                DpPrefixInfo { len, best_freq_by_pos, boost, sahen_suru }
            })
            .collect()
    }

    /// Build the segment for the DP span `start..end`, chosen as `dp_pos`.
    fn dp_segment(
        &self,
        chars: &[char],
        start: usize,
        end: usize,
        dp_pos: Option<PartOfSpeech>,
    ) -> Segment {
        let reading: String = chars[start..end].iter().collect();
        let mut candidates: Vec<DictionaryEntry> =
            self.lookup(&reading).into_iter().cloned().collect();
        // The DP chose this span *as* a specific POS (its connection
        // costs decided it); surface that POS's best candidate first
        // instead of the reading's raw-frequency leader. E.g.
        // ほそく+せつめい is won by the Noun slot (補足) because 細く
        // (連用形) cannot modify a noun, but 細く has the higher
        // frequency and would otherwise still display on top.
        if let Some(pos) = dp_pos {
            if let Some(k) = candidates.iter().position(|c| c.pos == pos) {
                if k > 0 {
                    let top = candidates.remove(k);
                    candidates.insert(0, top);
                }
            }
        }
        Segment {
            reading,
            start,
            len: end - start,
            candidates,
        }
    }

    /// Break up 2-char segments whose reading decomposes as (strong Particle
    /// single char) + (content word), when only the middle-of-a-sentence
    /// context makes the tail-as-Suffix reading (がき→書き) win in the DP.
    /// Turning がき into が+き lets the natural もの+が+き parse survive
    /// merge_affix_compounds — otherwise the Noun+Suffix reclass fuses
    /// もの+がき into 物書き and the whole bunsetsu collapses.
    ///
    /// Applied only to segments the DP judged as one word (via a single
    /// dict entry) — segments the DP already split remain untouched.
    ///
    /// The dominant-POS gate is critical. Without it, everyday 2-char
    /// content words that happen to start with a strong Particle kana
    /// (にく 肉 / はし 橋 / とき 時 / とち 土地 / のど 喉 / にわ 庭 /
    /// とし 年 …) get shredded into 助詞+単漢字 pairs — にく→に+苦,
    /// はし→は+市, とき→と+気, とち→と+血 — and the subsequent
    /// Noun+Particle merge with the next segment fuses the orphaned tail
    /// (く/し/き/ち) with the following particle so the original content
    /// word can no longer be recovered from ANY parse. The DP only keeps
    /// a 2-char reading whole via a tail-Suffix win when the segment's
    /// dominant candidate is a Suffix (がき: 書き Suffix 4400 tops 餓鬼
    /// Noun 4353 through PRIORITY_OVERRIDES); everyday Noun-dominant
    /// segments were kept whole for the right reason and must not be
    /// touched here.
    fn split_particle_head_segments(&self, segs: Vec<Segment>) -> Vec<Segment> {
        // A 2-char reading with a strong Noun/Verb/Adj runner-up alongside
        // its Suffix leader is an everyday content word wearing a Suffix
        // hat — 敵 (Noun 5474) alongside 的 (Suffix 7408) for てき,
        // 戦 (Noun 5x) alongside 戦 Suffix for せん, etc. Splitting drops
        // the content word from every reachable parse. がき's runner-up
        // is 餓鬼 (Noun 4353), so the threshold stays above that to keep
        // the がき→物書き Noun+Suffix rebuild firing.
        const CONTENT_RUNNER_UP_MIN: u32 = 4500;
        let mut out: Vec<Segment> = Vec::with_capacity(segs.len());
        for i in 0..segs.len() {
            let seg = &segs[i];
            let chars: Vec<char> = seg.reading.chars().collect();
            // 3+ char particle+predicate case: がよい (Suffix 通い 2769)
            // whose head が is a strong Particle and whose tail よい is
            // dominantly a predicate (良い Adjective 9158). A learning
            // boost on 通い can flip the DP into picking this 3-char
            // segment as the tail of a long compound-noun input like
            // てんき+がよい, at which point the visible surface would
            // become 天気通い. Splitting into が + よい lets the natural
            // 天気+が+よい parse survive (Devin PR #6 3rd round).
            //
            // 3+ char Particle+Noun-tail case (がまえ, がえり) is
            // structurally ambiguous — both the compound reading
            // (基本+構え, 学校+帰り) and the bunsetsu reading
            // (子供+が+前, 犬+が+襟) are valid Japanese with no dict
            // signal to separate them. Devin PR #6 rounds 7-8 asked
            // for opposite fixes on the same shape. The disambiguating
            // context is what follows: an existential-verb bunsetsu
            // tail (…+に+いる / …+に+ある / …+で+ある) means the
            // whole thing is a "X is at Y" location sentence, not a
            // compound. Action-verb tails (…+に+する, …+を+とる) keep
            // the compound intact so 基本構えにする / 防御構えをとる
            // still fuse.
            let followed_by_existential_bunsetsu = segs
                .get(i + 1)
                .zip(segs.get(i + 2))
                .map_or(false, |(nx, nx2)| {
                    let nx_top = nx.candidates.first();
                    let nx_is_locative_particle = nx_top
                        .map_or(false, |e| {
                            e.pos == PartOfSpeech::Particle
                                && matches!(e.surface.as_str(), "に" | "で")
                        });
                    // Match on the segment's READING (kana) rather than
                    // top surface: IPADIC lists each conjugation as a
                    // distinct entry, and past/negative/polite forms
                    // (居た, いない, いました, あった, ありません…) often
                    // lose the top slot to a homophone (いない → 以内
                    // Noun 7631, いた → 板 Noun, etc.). Fable-5 bug_004:
                    // the original surface-whitelist only caught
                    // present-tense forms, so こどもがまえにいた still
                    // fused into 子供構えにいた. The reading string is
                    // stable across all IPADIC conjugations.
                    let nx2_is_existence_verb =
                        is_existential_reading(&nx2.reading);
                    nx_is_locative_particle && nx2_is_existence_verb
                });
            if chars.len() >= 3
                && matches!(Self::dominant_pos(seg), Some(PartOfSpeech::Suffix))
                && (Self::tail_dominant_is_predicate(seg, self)
                    || followed_by_existential_bunsetsu)
            {
                let head_reading = chars[0].to_string();
                let tail_reading: String = chars[1..].iter().collect();
                let head_cands: Vec<DictionaryEntry> =
                    self.lookup(&head_reading).into_iter().cloned().collect();
                let tail_cands: Vec<DictionaryEntry> =
                    self.lookup(&tail_reading).into_iter().cloned().collect();
                if !head_cands.is_empty() && !tail_cands.is_empty() {
                    let head_start = seg.start;
                    let tail_char_len = chars.len() - 1;
                    out.push(Segment {
                        reading: head_reading,
                        start: head_start,
                        len: 1,
                        candidates: head_cands,
                    });
                    out.push(Segment {
                        reading: tail_reading,
                        start: head_start + 1,
                        len: tail_char_len,
                        candidates: tail_cands,
                    });
                    continue;
                }
            }
            if chars.len() != 2 {
                out.push(seg.clone());
                continue;
            }
            if !matches!(Self::dominant_pos(seg), Some(PartOfSpeech::Suffix)) {
                out.push(seg.clone());
                continue;
            }
            // Suffix wins on freq, but is there a strong content-word
            // runner-up on the SAME 2-char reading? If so the split
            // would strand it — bug [1] 残: てき split loses 敵 entirely
            // because the ensuing き+を Noun+Particle merge fuses き's
            // 気 with を into 気を, so no parse ever reaches 敵.
            let has_strong_content = seg.candidates.iter().any(|e| {
                matches!(
                    e.pos,
                    PartOfSpeech::Noun | PartOfSpeech::Verb | PartOfSpeech::Adjective
                ) && e.frequency >= CONTENT_RUNNER_UP_MIN
            });
            if has_strong_content {
                out.push(seg.clone());
                continue;
            }
            if !Self::right_reading_looks_like_particle_head(seg, self) {
                out.push(seg.clone());
                continue;
            }
            let head_reading = chars[0].to_string();
            let tail_reading = chars[1].to_string();
            let head_cands: Vec<DictionaryEntry> =
                self.lookup(&head_reading).into_iter().cloned().collect();
            let tail_cands: Vec<DictionaryEntry> =
                self.lookup(&tail_reading).into_iter().cloned().collect();
            if head_cands.is_empty() || tail_cands.is_empty() {
                out.push(seg.clone());
                continue;
            }
            let head_start = seg.start;
            let head_seg = Segment {
                reading: head_reading,
                start: head_start,
                len: 1,
                candidates: head_cands,
            };
            let tail_seg = Segment {
                reading: tail_reading,
                start: head_start + 1,
                len: 1,
                candidates: tail_cands,
            };
            out.push(head_seg);
            out.push(tail_seg);
        }
        out
    }

    /// Return the dominant (highest-frequency) PartOfSpeech for a segment, if any.
    ///
    /// Tie-breaker: on equal frequency, prefer content POS (Noun / Verb /
    /// Adjective) over affix POS (Suffix / Prefix). PRIORITY_OVERRIDES
    /// keys on (reading, surface) and therefore hits every entry with the
    /// same kanji regardless of POS — 山 Noun and 山 Suffix both land at
    /// 4500 after the override, and `max_by_key`'s "last wins" default
    /// picked the Suffix and vetoed the Noun+Particle merge that would
    /// have turned やまは into 山は (bug: kana top1 for that reading).
    fn dominant_pos(seg: &Segment) -> Option<PartOfSpeech> {
        seg.candidates
            .iter()
            .max_by(|a, b| {
                a.frequency
                    .cmp(&b.frequency)
                    .then_with(|| Self::pos_tiebreaker(a.pos).cmp(&Self::pos_tiebreaker(b.pos)))
            })
            .map(|e| e.pos)
    }

    /// Higher = wins ties in `dominant_pos`. Content POS beats functional
    /// POS, which beats affixes.
    fn pos_tiebreaker(pos: PartOfSpeech) -> u8 {
        match pos {
            PartOfSpeech::Noun | PartOfSpeech::Verb | PartOfSpeech::Adjective => 3,
            PartOfSpeech::Adverb | PartOfSpeech::Interjection => 2,
            PartOfSpeech::Particle
            | PartOfSpeech::Auxiliary
            | PartOfSpeech::Conjunction => 1,
            PartOfSpeech::Prefix | PartOfSpeech::Suffix | PartOfSpeech::Other => 0,
        }
    }

    /// Merge adjacent compound pairs into single segments.
    ///
    /// Rules:
    /// - Noun + Suffix     → compound noun (技術+的, 委員+会)
    /// - Prefix + Noun     → compound noun (各+国, 全+体)
    /// - Prefix + Suffix   → compound noun (何+回, 何+人)
    /// - Noun + Particle   → bunsetsu unit (雨+が, 私+は, 感謝+の)
    /// - Verb + Aux        → verbal complex (食べ+たい, 見た+かった)
    /// - Noun + Conj       → clause head (天気+だから, 学生+だが)
    ///
    /// Merged POS reflects the right element so the result does not
    /// re-trigger the same rule.
    /// Reclassify a segment's effective merge-time POS when it has a strong
    /// affix candidate that dominant_pos missed because a homograph wins on
    /// raw frequency. Common single-kana suffixes like か→化 (5054),
    /// かい→会 (3704), にん→人 (1859) lose the dominant race to か Particle
    /// (7424), かい Particle (4582), 忍 Noun (4206); without this the merge
    /// classifies せいじ+か as Noun+Particle and produces 政治か instead of
    /// 政治化, and skips なん+にん entirely so 何+忍 stays split.
    ///
    /// Only fires when the left-side POS makes an affix compound plausible
    /// (Noun or Prefix), and only when the Suffix candidate is common enough
    /// to be a real affix (freq ≥ 1500 — filters out と→都 800, は→派 649,
    /// が→画 366, で→出 1 for the everyday particle readings).
    ///
    /// The `dict` argument lets us peek inside the right segment: if its
    /// reading starts with a strong Particle (がき → が+き, 部+はい → は+
    /// い) and the remainder is a viable content word, the Noun+Suffix
    /// reclass would fuse across a natural Particle boundary. In that case
    /// we leave the dominant POS alone and let the merge fall through.
    fn effective_right_merge_pos(
        seg: &Segment,
        dominant: Option<PartOfSpeech>,
        left_pos: Option<PartOfSpeech>,
        left_reading: &str,
        next_after_right_dominant: Option<PartOfSpeech>,
        dict: &Dictionary,
    ) -> Option<PartOfSpeech> {
        const SUFFIX_MERGE_THRESHOLD: u32 = 1500;
        if !matches!(
            left_pos,
            Some(PartOfSpeech::Noun) | Some(PartOfSpeech::Prefix)
        ) {
            return dominant;
        }
        // Long left → treat as a compound-noun head. The Particle-head veto
        // is aimed at 2-char stand-alone nouns (もの+がき, 部+はい) where the
        // right-hand kana genuinely reads as Particle+content; once the left
        // is 3+ chars it is almost always a compound term (いいん+かい →
        // 委員会, てんらん+かい → 展覧会, しんさいいん+かい → 審査委員会,
        // きほん+がまえ → 基本構え, ぼうぎょ+がまえ → 防御構え), and the
        // trailing kai/sa/ka/nin/mae/eri reads as a Suffix.
        //
        // Exception: keep the veto firing when the right seg's tail is
        // dominantly a predicate (top-freq entry is Adjective / Verb).
        // よい's top is 良い Adjective 9158 → keep veto → 天気+がよい never
        // fuses into 天気通い even if learning-boost pushes the DP into
        // [てんき, がよい] (Devin PR #6 follow-up). Meanwhile まえ's top
        // is 前 Noun 7397 (舞え is only #2) so 基本+がまえ still merges
        // into 基本構え. Using the tail's dominant POS distinguishes real
        // predicates from Verb-homograph noise the previous `any` check
        // was fooled by (舞え for まえ, 彫り for えり).
        let left_long = left_reading.chars().count() >= 3
            && !Self::tail_dominant_is_predicate(seg, dict);
        // Auxiliary / Verb dominants are always bunsetsu heads — a Suffix
        // homograph like がき's 書き would still fuse もの+がき into 物
        // 書き and mask the intended もの+が+き parse; there is no verbal
        // form that is really a compound suffix.
        if matches!(
            dominant,
            Some(PartOfSpeech::Auxiliary) | Some(PartOfSpeech::Verb)
        ) {
            return dominant;
        }
        // Adjective dominant: allow the Suffix reclass only when the
        // Suffix homograph is legitimately compound-forming — the freq
        // floor 2000 lets ふか (不可 Suffix 2473 under 深 Adjective 6500 —
        // 使用不可 must fuse) through while keeping よい (酔い Suffix
        // 1542 under 良い Adjective 9158 — きぶん+よい must stay a
        // bunsetsu boundary; Devin PR #6 6th round #1).
        if matches!(dominant, Some(PartOfSpeech::Adjective)) {
            const ADJ_RECLASS_SUFFIX_MIN: u32 = 2000;
            if Self::top_frequency_of(seg, PartOfSpeech::Suffix) < ADJ_RECLASS_SUFFIX_MIN {
                return dominant;
            }
        }
        if matches!(dominant, Some(PartOfSpeech::Suffix)) {
            if !left_long && Self::right_reading_looks_like_particle_head(seg, dict) {
                // Downgrade to Noun so the (Noun, Noun) branch skips the
                // merge; the natural Particle-headed parse survives.
                return Some(PartOfSpeech::Noun);
            }
            return dominant;
        }
        // Dominant Prefix means the reading has a real Prefix role
        // (しん→新 3979 > 心 Suffix 2252). Reclassing it to a weaker Suffix
        // would fuse into the left compound and lose the Prefix reading
        // (bug: しん between 技術的 and 斎院 fusing as 技術的心 instead
        // of pairing with 斎院).
        //
        // Preservation policy:
        //   - Noun / Prefix next: ALWAYS preserve — traditional
        //     Prefix+Noun compound chain, freq of the Suffix homograph
        //     is irrelevant (Devin PR #6 4th round).
        //   - Adjective / Verb next: preserve ONLY if the Suffix
        //     homograph is weak (< 3000). ちょう (Suffix 町 2029) is
        //     weak so 超+面白い keeps the Prefix; ちゅう (Suffix 中
        //     3528) is strong so 期間+中+忙しい reclasses first and
        //     fuses 期間中 as Noun+Suffix (Devin PR #6 6th round #2).
        //   - No next: fall through to the Suffix strength check so
        //     会議+ちゅう / 期間+ちゅう alone also fuse.
        if matches!(dominant, Some(PartOfSpeech::Prefix)) {
            match next_after_right_dominant {
                Some(PartOfSpeech::Noun) | Some(PartOfSpeech::Prefix) => {
                    return dominant;
                }
                Some(PartOfSpeech::Adjective) | Some(PartOfSpeech::Verb) => {
                    const PREFIX_PROTECT_SUFFIX_MAX: u32 = 3000;
                    if Self::top_frequency_of(seg, PartOfSpeech::Suffix)
                        < PREFIX_PROTECT_SUFFIX_MAX
                    {
                        return dominant;
                    }
                    // Suffix is strong enough that the (Noun, Suffix)
                    // compound wins over the Prefix+predicate chain —
                    // fall through to Suffix reclass.
                }
                _ => {}
            }
        }
        // All other non-Particle/Noun dominants (Adverb, Adjective,
        // Conjunction, Interjection, Other) fall through to the Suffix
        // strength check below — 最新版's ばん is Adverb-dominant バン
        // (8530) but has Suffix 版 (3549), and there is no Adverb chain
        // to preserve, so the Suffix reclass should still fire.
        let has_strong_suffix = seg.candidates.iter().any(|e| {
            e.pos == PartOfSpeech::Suffix && e.frequency >= SUFFIX_MERGE_THRESHOLD
        });
        if !has_strong_suffix {
            return dominant;
        }
        if !left_long && Self::right_reading_looks_like_particle_head(seg, dict) {
            return dominant;
        }
        // Particle-dominant readings whose Suffix homograph is a niche
        // proper-noun ending (だけ → 岳 as in 剣岳/穂高岳) should stay
        // Particle in modern-text conversion — reclassifying to Suffix
        // makes 件だけ fuse into 県岳 (min freq 2574) instead of a
        // 件+だけ bunsetsu. Only fires when the dominant Particle is much
        // stronger than the strongest Suffix candidate.
        if Self::particle_dominates_suffix(seg) {
            return dominant;
        }
        Some(PartOfSpeech::Suffix)
    }

    /// Highest frequency among the segment's candidates of `pos`, or 0 when
    /// it has none.
    fn top_frequency_of(seg: &Segment, pos: PartOfSpeech) -> u32 {
        seg.candidates
            .iter()
            .filter(|e| e.pos == pos)
            .map(|e| e.frequency)
            .max()
            .unwrap_or(0)
    }

    /// True when the segment's Particle candidate is dramatically stronger
    /// than its Suffix candidate — the ratio ≥ 3 filters だけ (9713 vs 2574,
    /// ×3.77) while leaving か (7424 vs 5054, ×1.47) and かい (4582 vs 3704,
    /// ×1.24) firing as before.
    fn particle_dominates_suffix(seg: &Segment) -> bool {
        const PARTICLE_MIN: u32 = 6000;
        const PARTICLE_OVER_SUFFIX_RATIO: u32 = 3;
        let top_particle = Self::top_frequency_of(seg, PartOfSpeech::Particle);
        let top_suffix = Self::top_frequency_of(seg, PartOfSpeech::Suffix);
        top_particle >= PARTICLE_MIN
            && top_suffix > 0
            && top_particle >= top_suffix * PARTICLE_OVER_SUFFIX_RATIO
    }

    /// True when the segment's reading decomposes cleanly as
    /// (strong Particle single char) + (content word). Used to veto the
    /// Noun→Suffix merge reclass so the natural Particle-headed parse
    /// wins instead of being fused into a compound noun.
    ///
    /// Particle threshold 7000 is chosen so common bunsetsu markers (が
    /// 9814 / を 9430 / に 9113 / は 8968) all pass while an incidental
    /// homograph like で→出 (Suffix 1) never does.
    fn right_reading_looks_like_particle_head(seg: &Segment, dict: &Dictionary) -> bool {
        const HEAD_PARTICLE_MIN: u32 = 7000;
        const TAIL_CONTENT_MIN: u32 = 2000;
        let mut it = seg.reading.chars();
        let first = match it.next() {
            Some(c) => c,
            None => return false,
        };
        let tail: String = it.collect();
        if tail.is_empty() {
            return false;
        }
        let head_reading = first.to_string();
        let head_entries = dict.lookup(&head_reading);
        let head_strong = head_entries.iter().any(|e| {
            e.pos == PartOfSpeech::Particle && e.frequency >= HEAD_PARTICLE_MIN
        });
        if !head_strong {
            return false;
        }
        let tail_entries = dict.lookup(&tail);
        tail_entries.iter().any(|e| {
            matches!(
                e.pos,
                PartOfSpeech::Noun | PartOfSpeech::Verb | PartOfSpeech::Adjective
            ) && e.frequency >= TAIL_CONTENT_MIN
        })
    }

    /// True when the right segment's reading decomposes as (strong Particle
    /// single char) + (multi-char tail whose top-frequency lookup entry is
    /// Adjective or Verb). Distinguishes real predicate tails (よい → 良い
    /// Adjective 9158 top; ある → 有る Verb; いる → 居る Verb) from
    /// Noun-dominant tails whose Verb homograph is a lower-freq imperative /
    /// gerund noise (まえ → 前 Noun 7397 tops 舞え Verb 4137; えり → 衿
    /// Noun 4283 tops 彫り Verb 2160). Used inside the `left_long` gate
    /// so `てんき+がよい` under a learning boost cannot fuse into 天気通い
    /// while `きほん+がまえ` → 基本構え still does (Devin PR #6 follow-up).
    ///
    /// `dict.lookup` returns entries pre-sorted by frequency, so the first
    /// entry is the dominant reading.
    fn tail_dominant_is_predicate(seg: &Segment, dict: &Dictionary) -> bool {
        const HEAD_PARTICLE_MIN: u32 = 7000;
        let mut it = seg.reading.chars();
        let first = match it.next() {
            Some(c) => c,
            None => return false,
        };
        let tail: String = it.collect();
        // Single-char tails ('い', etc.) never carry a meaningful standalone
        // predicate reading in this context — 委員+かい must always be
        // free to merge into 委員会.
        if tail.chars().count() < 2 {
            return false;
        }
        let head_reading = first.to_string();
        let head_entries = dict.lookup(&head_reading);
        let head_strong = head_entries.iter().any(|e| {
            e.pos == PartOfSpeech::Particle && e.frequency >= HEAD_PARTICLE_MIN
        });
        if !head_strong {
            return false;
        }
        let tail_entries = dict.lookup(&tail);
        tail_entries.first().map_or(false, |top| {
            matches!(top.pos, PartOfSpeech::Adjective | PartOfSpeech::Verb)
        })
    }

    /// Reclassify the left segment's POS when a strong Prefix candidate would
    /// let the pair merge into an affix compound. IPADIC often has both a
    /// Prefix and a Noun surface for the same reading (さい: 際 Noun 4950 /
    /// 再 Prefix 4213; ふ: 歩 Noun 4764 / 不 Prefix 4503), and dominant_pos
    /// picks the Noun by raw freq. That kills the Prefix+Noun merge for
    /// さい+かくにん (再確認) and ふ+きょう (不況). A high 3500 threshold
    /// filters out marginal Prefix homographs like き→貴 (2087).
    fn effective_left_merge_pos(
        seg: &Segment,
        dominant: Option<PartOfSpeech>,
        right_pos: Option<PartOfSpeech>,
    ) -> Option<PartOfSpeech> {
        const PREFIX_MERGE_THRESHOLD: u32 = 3500;
        if !matches!(dominant, Some(PartOfSpeech::Noun)) {
            return dominant;
        }
        if !matches!(
            right_pos,
            Some(PartOfSpeech::Noun) | Some(PartOfSpeech::Suffix)
        ) {
            return dominant;
        }
        let has_strong_prefix = seg.candidates.iter().any(|e| {
            e.pos == PartOfSpeech::Prefix && e.frequency >= PREFIX_MERGE_THRESHOLD
        });
        if has_strong_prefix {
            Some(PartOfSpeech::Prefix)
        } else {
            dominant
        }
    }

    /// Noun + bare し (Verb-dominant since the サ変 する entries were added).
    ///
    /// The dictionary cannot tell a サ変名詞 (投稿+し = 投稿し) from a name or
    /// place (田中+し = 田中氏, 千葉+し = 千葉市): IPADIC's Noun.verbal flag is
    /// collapsed into Noun. Rather than pick one reading and leave the other
    /// on a separate segment, fuse the pair into one bunsetsu whose
    /// candidates interleave both readings per left noun — `<noun>し`,
    /// `<noun>氏`, `<noun>市` — so し stays the default, 氏 / 市 are one
    /// cycle away, and the LLM rerank sees all three in context.
    fn merge_noun_shi(
        left: &Segment,
        right: &Segment,
        cur: Option<PartOfSpeech>,
        nxt: Option<PartOfSpeech>,
    ) -> Option<Segment> {
        const LEFT_TOP: usize = 3;
        if right.reading != "し"
            || cur != Some(PartOfSpeech::Noun)
            || nxt != Some(PartOfSpeech::Verb)
        {
            return None;
        }
        let lefts: Vec<&DictionaryEntry> = left
            .candidates
            .iter()
            .filter(|e| {
                !matches!(
                    e.pos,
                    PartOfSpeech::Verb | PartOfSpeech::Adjective | PartOfSpeech::Auxiliary
                )
            })
            .take(LEFT_TOP)
            .collect();
        let base = lefts.first()?.frequency;
        let mut tails: Vec<&str> = vec!["し"];
        for t in ["氏", "市"] {
            if right.candidates.iter().any(|e| e.surface == t) {
                tails.push(t);
            }
        }
        let reading = format!("{}{}", left.reading, right.reading);
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut candidates: Vec<DictionaryEntry> = Vec::new();
        for l in &lefts {
            for t in &tails {
                let surface = format!("{}{}", l.surface, t);
                if !seen.insert(surface.clone()) {
                    continue;
                }
                // Strictly decreasing synthetic freq preserves the
                // interleaved order through the engine's score sort.
                const RANK_FREQUENCY_STEP: u32 = 10;
                let rank = candidates.len() as u32;
                candidates.push(DictionaryEntry {
                    reading: reading.clone(),
                    surface,
                    pos: PartOfSpeech::Verb,
                    frequency: base.saturating_sub(rank * RANK_FREQUENCY_STEP).max(1),
                });
            }
        }
        Some(Segment {
            reading,
            start: left.start,
            len: left.len + right.len,
            candidates,
        })
    }

    fn merge_affix_compounds(&self, mut segs: Vec<Segment>) -> Vec<Segment> {
        let mut i = 0;
        while i + 1 < segs.len() {
            let raw_cur = Self::dominant_pos(&segs[i]);
            let raw_nxt = Self::dominant_pos(&segs[i + 1]);
            // First pass: refine the right POS given the raw left POS. Then
            // refine the left POS given the refined right POS. Two passes let
            // Noun+Noun cases where BOTH sides need reclassification (さい+
            // かくにん where 再 Prefix is buried under 際 Noun and 確認 is a
            // straight Noun) still fire as Prefix+Noun.
            // Peek at the segment beyond the right (segs[i+2]). Used to
            // decide whether a Prefix-dominant right seg should keep its
            // Prefix role (a Noun follows → chainable) or be reclassed to
            // its Suffix homograph (nothing to chain into → fuse into the
            // left).
            let next_after_right_dominant = segs
                .get(i + 2)
                .and_then(|s| Self::dominant_pos(s));
            let nxt = Self::effective_right_merge_pos(
                &segs[i + 1],
                raw_nxt,
                raw_cur,
                &segs[i].reading,
                next_after_right_dominant,
                self,
            );
            let cur = Self::effective_left_merge_pos(&segs[i], raw_cur, nxt);
            if let Some(merged) = Self::merge_noun_shi(&segs[i], &segs[i + 1], cur, nxt) {
                segs.remove(i + 1);
                segs[i] = merged;
                i += 1;
                continue;
            }
            let is_noun_particle = matches!(
                (cur, nxt),
                (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Particle))
            );
            let merge_right_pos = match (cur, nxt) {
                // Noun+Particle: use Particle so the result doesn't re-trigger N+P
                (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Particle)) => {
                    Some(PartOfSpeech::Particle)
                }
                // Verb+Aux: verbal complex (食べ+たい, 見た+かった)
                (Some(PartOfSpeech::Verb), Some(PartOfSpeech::Auxiliary)) => {
                    Some(PartOfSpeech::Auxiliary)
                }
                // Noun+Conj: clause head (天気+だから, 学生+だが)
                (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Conjunction)) => {
                    Some(PartOfSpeech::Conjunction)
                }
                // Affix compounds: always produce Noun
                (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Suffix))
                | (Some(PartOfSpeech::Prefix), Some(PartOfSpeech::Noun))
                | (Some(PartOfSpeech::Prefix), Some(PartOfSpeech::Suffix)) => {
                    Some(PartOfSpeech::Noun)
                }
                _ => None,
            };
            let Some(synthetic_pos) = merge_right_pos else {
                i += 1;
                continue;
            };
            {
                let right = segs.remove(i + 1);
                let left = &mut segs[i];
                let merged_reading = format!("{}{}", left.reading, right.reading);
                // Which side plays which role in the synthetic surface? For
                // affix compounds we want to filter candidates to their role
                // (Prefix / Noun / Suffix) so the Cartesian product doesn't
                // pull in the same homograph that dominant_pos already
                // side-stepped (せいじ+か's か Particle at 7424).
                let (l_role, r_role) = match (cur, nxt) {
                    (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Suffix)) => {
                        (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Suffix))
                    }
                    (Some(PartOfSpeech::Prefix), Some(PartOfSpeech::Noun)) => {
                        (Some(PartOfSpeech::Prefix), Some(PartOfSpeech::Noun))
                    }
                    (Some(PartOfSpeech::Prefix), Some(PartOfSpeech::Suffix)) => {
                        (Some(PartOfSpeech::Prefix), Some(PartOfSpeech::Suffix))
                    }
                    // Noun+Particle: filter the right side to Particle POS
                    // only. Without this, take_top's top-5 pulls in the
                    // homograph Noun candidates for common trailing
                    // particles (は→刃/歯/覇/葉, の→之/野/盧) and the
                    // Cartesian product ships nonsense compounds like
                    // 後刃 / 私之 / 跡刃 as visible candidates. Left stays
                    // unfiltered so the dictionary's kana entry for the
                    // stem (わたし, あと …) keeps surfacing alongside the
                    // kanji form. Verb+Aux and Noun+Conj get the same
                    // treatment for the same reason (auxiliary / conjunction
                    // homographs would otherwise leak through).
                    (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Particle)) => {
                        (None, Some(PartOfSpeech::Particle))
                    }
                    (Some(PartOfSpeech::Verb), Some(PartOfSpeech::Auxiliary)) => {
                        (None, Some(PartOfSpeech::Auxiliary))
                    }
                    (Some(PartOfSpeech::Noun), Some(PartOfSpeech::Conjunction)) => {
                        (None, Some(PartOfSpeech::Conjunction))
                    }
                    _ => (None, None),
                };
                let merged_candidates = {
                    // For Noun+Particle, always use Cartesian product: the DP
                    // already chose N+P over any homophone dict entry (e.g.
                    // きょうは→教派), so preserving that intent is correct.
                    let skip_dict = is_noun_particle;
                    let from_dict: Vec<DictionaryEntry> = if skip_dict {
                        vec![]
                    } else {
                        self.lookup(&merged_reading).into_iter().cloned().collect()
                    };
                    if !from_dict.is_empty() {
                        from_dict
                    } else {
                        // Synthetic: Cartesian product of top-5 candidates
                        // from each side, filtered by role when this is an
                        // affix compound. Filtering falls back to the raw
                        // top-5 if the role-filtered list is empty (defensive
                        // — shouldn't happen once effective_right_merge_pos
                        // fires, but keeps the merge productive either way).
                        //
                        // Additionally probe alternative 2-piece splits of
                        // the merged reading: when the DP picked さいかく+
                        // にん (才覚 4426 + 人 Suffix 1859) the primary
                        // cartesian top is 才覚人 at 1859, but the same
                        // reading also decomposes as さい+かくにん (再/際
                        // + 確認). Merging those alternatives into the
                        // candidate list keeps 再確認 / 何時間 reachable
                        // instead of disappearing under a suboptimal DP
                        // choice.
                        // Widened to 5 (was 3) so common Suffix homograph
                        // groups still surface their long-tail members: for
                        // か, top-5 Suffix reaches 家 (rank 5), keeping
                        // 政治家 / 芸術家 / 研究家 discoverable next to the
                        // 化 leader from a single reading.
                        fn take_top<'a>(
                            compounds: &'a [DictionaryEntry],
                            role: Option<PartOfSpeech>,
                        ) -> Vec<&'a DictionaryEntry> {
                            if let Some(p) = role {
                                // Functional POS are near-closed classes
                                // where the top-frequency entry is the
                                // modern-Japanese default and the long
                                // tail is archaic/rare (の's Particle
                                // homograph 之, は's Particle homograph
                                // 巴, だ's Auxiliary homograph 抱 …).
                                // Enumerating those on the Cartesian
                                // product produces "後之" / "私之" style
                                // nonsense candidates. Cap to top-1 for
                                // Particle / Auxiliary / Conjunction; the
                                // open-class Suffix / Noun / Prefix roles
                                // still enumerate the top-5 so long-tail
                                // homographs (家 for か) stay reachable.
                                let cap = match p {
                                    PartOfSpeech::Particle
                                    | PartOfSpeech::Auxiliary
                                    | PartOfSpeech::Conjunction => 1,
                                    _ => 5,
                                };
                                let filtered: Vec<&DictionaryEntry> = compounds
                                    .iter()
                                    .filter(|e| e.pos == p)
                                    .take(cap)
                                    .collect();
                                if !filtered.is_empty() {
                                    return filtered;
                                }
                            }
                            compounds.iter().take(5).collect()
                        }
                        // Noun+Particle / Verb+Aux: the left side's role is
                        // fixed by the merge rule, so drop homographs of the
                        // opposite class before the Cartesian product.
                        // Otherwise これ's imperative Verbs (凝れ / 梱れ) ship
                        // 凝れに for これに, and して's Noun 仕手 ships
                        // 仕手ください for してください.
                        let is_verb_aux = matches!(
                            (cur, nxt),
                            (Some(PartOfSpeech::Verb), Some(PartOfSpeech::Auxiliary))
                        );
                        let left_filtered: Vec<DictionaryEntry> = if is_noun_particle {
                            left.candidates
                                .iter()
                                .filter(|e| {
                                    !matches!(
                                        e.pos,
                                        PartOfSpeech::Verb
                                            | PartOfSpeech::Adjective
                                            | PartOfSpeech::Auxiliary
                                    )
                                })
                                .cloned()
                                .collect()
                        } else if is_verb_aux {
                            left.candidates
                                .iter()
                                .filter(|e| {
                                    matches!(
                                        e.pos,
                                        PartOfSpeech::Verb
                                            | PartOfSpeech::Adjective
                                            | PartOfSpeech::Auxiliary
                                    )
                                })
                                .cloned()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let left_pool: &[DictionaryEntry] = if left_filtered.is_empty() {
                            &left.candidates
                        } else {
                            &left_filtered
                        };
                        let left_tops = take_top(left_pool, l_role);
                        let right_tops = take_top(&right.candidates, r_role);
                        let merged = merged_reading.clone();
                        let mut compounds: Vec<DictionaryEntry> = left_tops
                            .iter()
                            .flat_map(|l| {
                                let merged = merged.clone();
                                right_tops.iter().map(move |r| DictionaryEntry {
                                    reading: merged.clone(),
                                    surface: format!("{}{}", l.surface, r.surface),
                                    pos: synthetic_pos,
                                    frequency: l.frequency.min(r.frequency),
                                })
                            })
                            .collect();
                        // The 2-piece probe recovers Noun+Suffix / Prefix+Noun
                        // compounds. For a Noun+Particle merge its Noun+Noun
                        // alternatives swallow the particle into a bare
                        // compound — はなし+が → 花+滋賀 (5581) outranked
                        // 話が — which can't head a particle-terminated
                        // bunsetsu, so skip it there.
                        if !is_noun_particle {
                            compounds.extend(
                                self.probe_2piece_alternatives(&merged_reading, r_role),
                            );
                        }
                        // Sort highest-freq first, then drop duplicate
                        // surfaces globally (not just adjacent — same-surface
                        // entries land far apart when many surfaces share the
                        // same freq band and would slip past dedup_by).
                        compounds.sort_by(|a, b| b.frequency.cmp(&a.frequency));
                        let mut seen: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        compounds.retain(|e| seen.insert(e.surface.clone()));
                        // 30 keeps the long-tail Suffix homograph reachable
                        // (for せいじか, top-5 Suffix × top-5 left Noun fills
                        // 25 slots at freq bands 5054/3255/2784/2682/2598 —
                        // 家 sits in the last band).
                        const MAX_COMPOUND_CANDIDATES: usize = 30;
                        compounds.truncate(MAX_COMPOUND_CANDIDATES);
                        compounds
                    }
                };
                *left = Segment {
                    reading: merged_reading,
                    start: left.start,
                    len: left.len + right.len,
                    candidates: merged_candidates,
                };
                // Don't advance i — the new merged segment may itself be mergeable.
            }
        }
        segs
    }

    /// Enumerate 2-piece decompositions of a merged reading whose left half
    /// resolves to a Noun/Prefix and right half to a Noun/Suffix, and return
    /// the top-scoring cartesian entries as extra candidates.
    ///
    /// The DP occasionally picks a longer left prefix that gives a low-freq
    /// compound (さいかく+人 = 才覚人 at 1859) when a shorter Prefix+Noun
    /// split of the same reading would produce a much stronger word (さい+
    /// かくにん = 再/際 + 確認 at ≥4213). Merging the alternative splits into
    /// the candidate pool keeps those forms discoverable without needing a
    /// bespoke dict entry per compound.
    fn probe_2piece_alternatives(
        &self,
        reading: &str,
        intent_right_role: Option<PartOfSpeech>,
    ) -> Vec<DictionaryEntry> {
        // Entries tried on each side of a split.
        const PIECE_TOP: usize = 4;
        // Right Noun frequency that counts as a real compound-forming word,
        // and Prefix frequency below which a 1-char Prefix is a weak homograph.
        const STRONG_RIGHT_NOUN_MIN: u32 = 5000;
        const STRONG_PREFIX_MIN: u32 = 3000;
        let chars: Vec<char> = reading.chars().collect();
        if chars.len() < 3 {
            // 2-char readings can only split as 1+1; the merge already
            // produced that cartesian, so alternatives contribute nothing.
            return Vec::new();
        }
        let mut byte_offsets = vec![0usize];
        for c in &chars {
            let prev = byte_offsets.last().copied().unwrap_or(0);
            byte_offsets.push(prev + c.len_utf8());
        }
        let mut out: Vec<DictionaryEntry> = Vec::new();
        for split in 1..chars.len() {
            let (split_byte, end_byte) = (byte_offsets[split], byte_offsets[chars.len()]);
            let left_reading = &reading[..split_byte];
            let right_reading = &reading[split_byte..end_byte];
            let left_char_count = split;
            let right_char_count = chars.len() - split;
            let left_entries = self.lookup(left_reading);
            let right_entries = self.lookup(right_reading);
            if left_entries.is_empty() || right_entries.is_empty() {
                continue;
            }
            for left_entry in left_entries.iter().take(PIECE_TOP) {
                if !matches!(left_entry.pos, PartOfSpeech::Noun | PartOfSpeech::Prefix) {
                    continue;
                }
                for right_entry in right_entries.iter().take(PIECE_TOP) {
                    if !matches!(right_entry.pos, PartOfSpeech::Noun | PartOfSpeech::Suffix) {
                        continue;
                    }
                    // Noun+Noun alternatives are only trustworthy when the
                    // right side looks like a real compound-forming word:
                    // multi-char AND high-freq (≥ 5000, matching entries
                    // like 時間 9523, 確認 5030, 学校 8376). Single-char
                    // right pieces are almost always Suffix-role in
                    // practice (し→市, か→化, き→気) and their Noun
                    // homographs degenerate into nonsense compounds like
                    // お願い+市 or 何+忍 that would sort above the
                    // legitimate Noun+Suffix product on raw freq alone.
                    if left_entry.pos == PartOfSpeech::Noun
                        && right_entry.pos == PartOfSpeech::Noun
                        && (right_char_count < 2 || right_entry.frequency < STRONG_RIGHT_NOUN_MIN)
                    {
                        continue;
                    }
                    // Intent-based filter for Noun+Suffix merges: when the
                    // alt's right piece is not itself a Suffix, require BOTH
                    // (a) the right piece's dominant POS is Noun AND
                    // (b) the alt's Noun surface freq is ≥ 5000.
                    // Rationale (Devin PR #6 4th round):
                    //   - 最新+晩 for さいしんばん: 晩 is Noun 5892 ≥ 5000,
                    //     BUT ばん's dominant POS is バン Adverb, so (a)
                    //     fails → skip. Keeps 最新版 on top.
                    //   - 再+新盤 for さいしんばん: しんばん's dominant is
                    //     新盤 Noun (a passes), BUT 新盤 freq 4378 < 5000,
                    //     so (b) fails → skip. Keeps 最新版 on top.
                    //   - 何+時間 for なんじかん: じかん's dominant is 時間
                    //     Noun (a) AND 時間 freq 9523 ≥ 5000 (b) → keep.
                    //     Prior test `affix_merge_survives_user_scorer_boost`
                    //     still passes.
                    // Non-Suffix intents keep the full alternatives.
                    if matches!(intent_right_role, Some(PartOfSpeech::Suffix))
                        && right_entry.pos != PartOfSpeech::Suffix
                    {
                        let right_dominant_is_noun = right_entries
                            .first()
                            .map_or(false, |top| top.pos == PartOfSpeech::Noun);
                        if !right_dominant_is_noun || right_entry.frequency < STRONG_RIGHT_NOUN_MIN {
                            continue;
                        }
                    }
                    // Guard against 1-char Prefix+Noun where the "Prefix"
                    // is a weak homograph — same reasoning as the Noun+Noun
                    // rule above.
                    if left_entry.pos == PartOfSpeech::Prefix
                        && left_char_count < 2
                        && left_entry.frequency < STRONG_PREFIX_MIN
                    {
                        continue;
                    }
                    out.push(DictionaryEntry {
                        reading: reading.to_string(),
                        surface: format!("{}{}", left_entry.surface, right_entry.surface),
                        pos: PartOfSpeech::Noun,
                        frequency: left_entry.frequency.min(right_entry.frequency),
                    });
                }
            }
        }
        out
    }

    /// Build candidate entries for a reading the user has forced into a single
    /// segment via a manual boundary resize.
    ///
    /// A flat [`lookup`](Self::lookup) returns nothing for a multi-token reading
    /// such as a particle glued onto a verb ("がふる"), so the segment would
    /// otherwise collapse to bare kana and could never rerank to the intended
    /// word. In that case we sub-segment the reading (reusing the DP segmenter +
    /// affix merge) and return the Cartesian product of each piece's top
    /// candidates, mirroring [`merge_affix_compounds`](Self::merge_affix_compounds)
    /// — so the forced segment still surfaces real words (が降る).
    pub fn candidates_for_unit(&self, reading: &str) -> Vec<DictionaryEntry> {
        // Real word or known compound — use the dictionary entries directly.
        let direct: Vec<DictionaryEntry> = self.lookup(reading).into_iter().cloned().collect();
        if !direct.is_empty() {
            return direct;
        }

        // Decompose the multi-token reading and recombine its pieces.
        let subs = self.segment(reading);
        if subs.len() < 2 {
            return direct; // can't decompose further; caller falls back to kana
        }

        const PER_SEG: usize = 3;
        const MAX_TOTAL: usize = 12;
        // Iteratively expand the Cartesian product, keeping the highest-frequency
        // combinations so the candidate list stays bounded.
        let mut combos: Vec<(String, u32)> = vec![(String::new(), u32::MAX)];
        for sub in &subs {
            let tops: Vec<&DictionaryEntry> = sub.candidates.iter().take(PER_SEG).collect();
            let mut next: Vec<(String, u32)> = Vec::new();
            if tops.is_empty() {
                // No dictionary entry for this piece — carry its kana through.
                for (acc, freq) in &combos {
                    next.push((format!("{}{}", acc, sub.reading), *freq));
                }
            } else {
                for (acc, freq) in &combos {
                    for t in &tops {
                        next.push((format!("{}{}", acc, t.surface), (*freq).min(t.frequency)));
                    }
                }
            }
            next.sort_by_key(|(_, freq)| std::cmp::Reverse(*freq));
            next.truncate(MAX_TOTAL);
            combos = next;
        }

        combos
            .into_iter()
            .map(|(surface, frequency)| DictionaryEntry {
                reading: reading.to_string(),
                surface,
                pos: PartOfSpeech::Other,
                frequency,
            })
            .collect()
    }

    /// Return a slice of user-added entries.
    pub fn user_entries(&self) -> &[DictionaryEntry] {
        &self.entries[self.user_start..]
    }

    /// Replace all user entries. Removes old user entries from the trie
    /// and adds new ones.
    pub fn replace_user_entries(&mut self, new_entries: Vec<DictionaryEntry>) {
        // Remove old user entries from trie
        for idx in self.user_start..self.entries.len() {
            self.trie.remove(&self.entries[idx].reading, idx);
        }
        // Truncate to builtin only
        self.entries.truncate(self.user_start);
        // Add new entries
        for entry in new_entries {
            self.add_entry(entry);
        }
    }

    /// Total number of entries in the dictionary.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return the default path for the user dictionary file.
    pub fn default_user_dict_path() -> io::Result<PathBuf> {
        let data_dir = std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
                PathBuf::from(home).join(".local/share")
            })
            .join("bonolith");
        Ok(data_dir.join("user_dict.json"))
    }

    /// Construct a dictionary attached to the default SQLite store at
    /// `~/.local/share/bonolith/dict.sqlite`, with all user entries loaded
    /// in memory. Runs legacy JSON migration on first call. Used by the
    /// CLI and dialog flows that previously built a fresh Dictionary
    /// with JSON-backed persistence.
    pub fn with_default_store() -> io::Result<Self> {
        let store = Arc::new(DictStore::open_default_with_migration()?);
        let mut dict = Dictionary::new();
        dict.attach_store(store);
        dict.load_from_store()?;
        Ok(dict)
    }

    /// Export user dictionary entries to a JSON file.
    pub fn export(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.entries[self.user_start..])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(path, json)
    }

    /// Import entries from a JSON file, adding them as user entries.
    /// Duplicate entries (same reading + surface) are skipped.
    pub fn import(&mut self, path: &Path) -> io::Result<usize> {
        let entries = read_and_parse_dict(path)?;
        let mut added = 0;
        for entry in entries {
            if !self.has_entry(&entry.reading, &entry.surface) {
                self.add_entry(entry);
                added += 1;
            }
        }
        Ok(added)
    }

    /// Check if an entry with the given reading and surface already exists.
    fn has_entry(&self, reading: &str, surface: &str) -> bool {
        self.lookup(reading).iter().any(|e| e.surface == surface)
    }

    /// Frequency of the loaded (reading, surface, pos) entry — after
    /// PRIORITY_OVERRIDES — or the highest one if it was loaded twice.
    fn loaded_frequency(&self, reading: &str, surface: &str, pos: PartOfSpeech) -> Option<u32> {
        self.lookup(reading)
            .iter()
            .filter(|e| e.surface == surface && e.pos == pos)
            .map(|e| e.frequency)
            .max()
    }

    /// Add synthesized (reading, surface, pos, frequency) forms, skipping any
    /// pair that is already in the dictionary. The generators collect first
    /// and add here because `add_entry` needs `&mut self`.
    fn add_generated_entries(
        &mut self,
        generated: impl IntoIterator<Item = (String, String, PartOfSpeech, u32)>,
    ) {
        for (reading, surface, pos, frequency) in generated {
            if self.has_entry(&reading, &surface) {
                continue;
            }
            self.add_entry(DictionaryEntry { reading, surface, pos, frequency });
        }
    }

    fn load_builtin(&mut self) {
        let overrides: std::collections::HashMap<(&str, &str), u32> = PRIORITY_OVERRIDES
            .iter()
            .map(|&(r, s, f)| ((r, s), f))
            .collect();

        // Reading/surface stems extracted from PRIORITY_OVERRIDES verb entries.
        // For each override that names a kanji-preferred verb base form (e.g.
        // つくる → 作る), we treat every inflection whose reading starts with
        // "つく" *and* whose surface starts with "作" as belonging to the same
        // family, and raise it to the base override's frequency. That lifts
        // 作った / 作って / 作っている / 作ります / 作られる in one shot,
        // instead of listing every form.
        let verb_families = collect_verb_stems(PRIORITY_OVERRIDES);

        // Precompute the top RAW kanji-form frequency per (reading, POS) for
        // Verb/Adjective/Noun. Used below to cap emphatic-katakana surface
        // variants (ツクった / カエった / ハサんだ / モノ / コト …) that
        // IPADIC assigns unrealistically low costs to; without the cap, the
        // compound ×2 boost or a marginal +50 lead over the kanji dominant
        // lets them dominate the canonical form of the same reading.
        //
        // The cap deliberately uses raw IPADIC freq (not the post-override
        // value), so a PRIORITY_OVERRIDES bump like つくる→作る at 12000 only
        // lifts the kanji form itself — the kata variant is capped just below
        // the raw kanji ceiling and ends up ranked below every hiragana form
        // in the family, not sandwiched between the elevated kanji and the
        // untouched hiragana.
        let mut max_kanji_freq: std::collections::HashMap<(&'static str, PartOfSpeech), u32> =
            std::collections::HashMap::new();
        for &(reading, surface, pos, freq) in builtin_dict::BUILTIN_ENTRIES {
            if !matches!(
                pos,
                PartOfSpeech::Verb | PartOfSpeech::Adjective | PartOfSpeech::Noun
            ) {
                continue;
            }
            if !contains_kanji(surface) {
                continue;
            }
            max_kanji_freq
                .entry((reading, pos))
                .and_modify(|v| *v = (*v).max(freq))
                .or_insert(freq);
        }

        for &(reading, surface, pos, frequency) in builtin_dict::BUILTIN_ENTRIES {
            // Overrides on these function-word readings (よう / ない / なけれ …)
            // must not also lift the stray Verb entry
            // with the same kana (よう = 酔う), which would then win verb
            // 連体形 parses like よう+鳴き for ようなきがします.
            let skip_override = pos == PartOfSpeech::Verb
                && FUNCTION_WORD_OVERRIDE_READINGS.contains(&reading);
            let mut frequency = if skip_override {
                frequency
            } else {
                overrides
                    .get(&(reading, surface))
                    .copied()
                    .unwrap_or(frequency)
            };

            if matches!(pos, PartOfSpeech::Verb | PartOfSpeech::Adjective) {
                // Family-based elevation: propagate the base override's freq
                // to every inflected kanji surface of the same verb family.
                for &(read_stem, surf_stem, boost) in &verb_families {
                    if reading.starts_with(read_stem) && surface.starts_with(surf_stem) {
                        if frequency < boost {
                            frequency = boost;
                        }
                        break;
                    }
                }
            }
            // Emphatic-katakana cap: keep the kata variant in candidates but
            // never above the reading's canonical kanji form. Applied to
            // Verb / Adjective / Noun — the same IPADIC artifact that makes
            // ツクった beat 作った also makes モノ (3302) beat 物 (3248) and
            // コト (2795) beat 事 (1188) for common everyday nouns.
            if matches!(
                pos,
                PartOfSpeech::Verb | PartOfSpeech::Adjective | PartOfSpeech::Noun
            ) && is_kata_dominant(surface)
            {
                if let Some(&kanji_top) = max_kanji_freq.get(&(reading, pos)) {
                    // Stay this far below the kanji form, but never under the floor.
                    const KATA_BELOW_KANJI_MARGIN: u32 = 200;
                    const KATA_CAP_FLOOR: u32 = 500;
                    let cap = kanji_top
                        .saturating_sub(KATA_BELOW_KANJI_MARGIN)
                        .max(KATA_CAP_FLOOR);
                    if frequency > cap {
                        frequency = cap;
                    }
                }
            }

            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos,
                frequency,
            });
        }
        self.load_symbol_entries();
        self.load_emoji_entries();
        // After the supplements so hand-tuned entries (つよく 7500, …) win the
        // has_entry check and are not duplicated at the lower base freq.
        self.load_i_adjective_renyou_forms();
        self.load_verb_desiderative_forms();
    }

    /// Synthesize the desiderative family (〜たい / 〜たくない / 〜たかった /
    /// 〜たくて) for every kanji verb, derived from its 〜ます form.
    ///
    /// `generate_dict` emits 連用形+ます but no 連用形+たい, so only the
    /// hand-listed 食べたい existed: いきたい fell apart into
    /// 胃奇態 / 行き+帯. The 〜ます entry already has the right stem
    /// (行き / 食べ / 書き) for every conjugation class, and its loaded
    /// frequency (including PRIORITY_OVERRIDES) ranks homographs the same
    /// way the polite form does.
    fn load_verb_desiderative_forms(&mut self) {
        const FORMS: &[&str] = &["たい", "たくない", "たかった", "たくて"];
        // Negative forms, generated for 一段 verbs only: their 未然形 equals
        // the 連用形 stem (見ます → 見ない), whereas 五段 changes the vowel
        // (書きます → 書かない) and needs conjugation data we don't keep.
        // Without these, 1-kana stems lose to Prefix homographs:
        // みなければ → 未+なければ, ねない → 根+ない.
        const NEG_FORMS: &[&str] = &["ない", "なければ", "なかった", "なくて"];
        let mut generated: Vec<(String, String, u32)> = Vec::new();
        for &(reading, surface, pos, _) in builtin_dict::BUILTIN_ENTRIES {
            if pos != PartOfSpeech::Verb || !contains_kanji(surface) {
                continue;
            }
            let (Some(read_stem), Some(surf_stem)) =
                (reading.strip_suffix("ます"), surface.strip_suffix("ます"))
            else {
                continue;
            };
            if read_stem.is_empty() || !contains_kanji(surf_stem) {
                continue;
            }
            let Some(freq) = self.loaded_frequency(reading, surface, PartOfSpeech::Verb) else {
                continue;
            };
            for form in FORMS {
                let r = format!("{read_stem}{form}");
                let s = format!("{surf_stem}{form}");
                if !self.has_entry(&r, &s) {
                    generated.push((r, s, freq));
                }
            }
            // 一段 iff stem+る is itself a verb with the same kanji stem
            // (見+る, 食べ+る, 生き+る); 五段 連用形+る (書き+る) is not a word.
            // カ変 来ます (き+る ≠ くる) fails this and is listed explicitly.
            let is_ichidan = self.lookup(&format!("{read_stem}る")).iter().any(|e| {
                e.pos == PartOfSpeech::Verb && e.surface == format!("{surf_stem}る")
            });
            if is_ichidan {
                for form in NEG_FORMS {
                    let r = format!("{read_stem}{form}");
                    let s = format!("{surf_stem}{form}");
                    if !self.has_entry(&r, &s) {
                        generated.push((r, s, freq));
                    }
                }
            }
        }
        // カ変 来る: 未然形 こ, unlike the 連用形 き its ます form gives.
        if let Some(freq) = self
            .lookup("きます")
            .iter()
            .filter(|e| e.surface == "来ます")
            .map(|e| e.frequency)
            .max()
        {
            for form in NEG_FORMS {
                generated.push((format!("こ{form}"), format!("来{form}"), freq));
            }
        }
        self.add_generated_entries(
            generated
                .into_iter()
                .map(|(reading, surface, frequency)| (reading, surface, PartOfSpeech::Verb, frequency)),
        );
    }

    /// Synthesize the 連用形 family (~く / ~くて / ~くない / 名詞形 ~さ) for
    /// every kanji い-adjective in the built-in dictionary.
    ///
    /// IPADIC (as filtered by `generate_dict`) ships the base form (鈍い) and
    /// the ~かった family, but no ~く forms. Without a whole-form entry the DP
    /// shreds the reading into nonsense (にぶく → に+ぶ+く, まずく → ま+ずく,
    /// かたく → 家宅) and the adjective never surfaces. Each generated form
    /// inherits its base form's frequency so it ranks against homographs on
    /// the same footing as the base adjective does; existing hand-tuned
    /// entries (e.g. つよく 7500) are left untouched.
    ///
    /// Stems shorter than 2 kana are skipped: よい → よく / いい → いく would
    /// collide with the hugely frequent adverb よく and the verb 行く.
    fn load_i_adjective_renyou_forms(&mut self) {
        const FORMS: &[&str] = &["く", "くて", "くない", "さ"];
        // Collect first: add_entry needs &mut self.
        let mut generated: Vec<(String, String, PartOfSpeech, u32)> = Vec::new();
        for &(reading, surface, pos, _) in builtin_dict::BUILTIN_ENTRIES {
            if pos != PartOfSpeech::Adjective || !contains_kanji(surface) {
                continue;
            }
            // Loaded frequency, so PRIORITY_OVERRIDES on the base form carry over.
            let Some(freq) = self.loaded_frequency(reading, surface, PartOfSpeech::Adjective)
            else {
                continue;
            };
            let (Some(read_stem), Some(surf_stem)) =
                (reading.strip_suffix('い'), surface.strip_suffix('い'))
            else {
                continue;
            };
            if read_stem.chars().count() < 2 || surf_stem.is_empty() {
                continue;
            }
            // 〜いい compounds (格好いい, 仲いい) conjugate through よい:
            // the 連用形 is 〜よく, never 〜いく.
            if reading.ends_with("いい") {
                continue;
            }
            for form in FORMS {
                let r = format!("{read_stem}{form}");
                let s = format!("{surf_stem}{form}");
                if !self.has_entry(&r, &s) {
                    // 名詞形 〜さ (長さ / 鈍さ) is a noun, not an adjective form.
                    let pos = if *form == "さ" {
                        PartOfSpeech::Noun
                    } else {
                        PartOfSpeech::Adjective
                    };
                    generated.push((r, s, pos, freq));
                }
            }
        }
        self.add_generated_entries(generated);
    }

    /// Load emoji entries from the embedded TSV data.
    /// Emoji are added with low frequency so they appear after regular candidates.
    fn load_emoji_entries(&mut self) {
        const EMOJI_TSV: &str = include_str!("../../../data/emoji.tsv");
        const EMOJI_BASE_FREQ: u32 = 500;
        // Each later emoji for the same reading ranks this much lower.
        const EMOJI_RANK_STEP: u32 = 10;

        for line in EMOJI_TSV.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((reading, emojis)) = line.split_once('\t') else {
                continue;
            };
            for (i, emoji) in emojis.split_whitespace().enumerate() {
                self.add_entry(DictionaryEntry {
                    reading: reading.to_string(),
                    surface: emoji.to_string(),
                    pos: PartOfSpeech::Other,
                    frequency: EMOJI_BASE_FREQ.saturating_sub(i as u32 * EMOJI_RANK_STEP),
                });
            }
        }
    }

    /// Load symbol/special character entries not found in IPADIC.
    fn load_symbol_entries(&mut self) {
        let symbols: &[(&str, &[&str])] = &[
            ("やじるし", &["→", "←", "↑", "↓", "⇒", "⇐", "⇑", "⇓", "↔", "↕"]),
            ("みぎ", &["→", "⇒"]),
            ("ひだり", &["←", "⇐"]),
            ("うえ", &["↑", "⇑"]),
            ("した", &["↓", "⇓"]),
            ("さんかく", &["△", "▲", "▽", "▼"]),
            ("しかく", &["□", "■", "◇", "◆"]),
            ("ほし", &["☆", "★"]),
            ("こめ", &["※"]),
            ("から", &["〜", "～"]),
            ("てん", &["・", "…", "‥", "、"]),
            // "まる" used to appear twice — one row for the shape group
            // (○◎●◯), one adding 。 to the front — so lookup returned
            // ○/◎/● at two frequency tiers each. Merge into one row with
            // 。 first (the sentence terminator is the more common intent
            // in Japanese text) followed by the shape variants.
            ("まる", &["。", "○", "◎", "●", "◯"]),
            ("かっこ", &["「」", "「", "」", "『』", "『", "』", "【】", "【", "】", "（）", "（", "）", "〔〕", "［］", "｛｝", "〈〉", "《》"]),
            ("かぎかっこ", &["「」", "「", "」", "『』", "『", "』"]),
            ("すみかっこ", &["【】", "【", "】"]),
            ("まるかっこ", &["（）", "（", "）"]),
            ("ゆうびん", &["〒"]),
        ];
        // Low base frequency (like emoji): a symbol shortcut must stay reachable
        // when its reading has no real word (やじるし, かっこ), but must never
        // outrank a common homophone word. At 8000 these clobbered everyday
        // words — e.g. した→↓ beat 舌/下/した, うえ→↑ beat 上, から→〜 beat から.
        const SYMBOL_BASE_FREQ: u32 = 500;
        for &(reading, surfaces) in symbols {
            for (i, &surface) in surfaces.iter().enumerate() {
                self.add_entry(DictionaryEntry {
                    reading: reading.to_string(),
                    surface: surface.to_string(),
                    pos: PartOfSpeech::Other,
                    // First candidate keeps the highest frequency within the group.
                    frequency: SYMBOL_BASE_FREQ.saturating_sub(i as u32 * 10),
                });
            }
        }

        // Common auxiliary verb compound forms not in IPADIC
        let auxiliaries: &[(&str, &str)] = &[
            ("ましょう", "ましょう"),
            ("ません", "ません"),
            ("ました", "ました"),
            ("ませんでした", "ませんでした"),
            ("でしょう", "でしょう"),
            ("でした", "でした"),
            ("ですが", "ですが"),
            // 〜みたい (様態): absent from IPADIC as a whole word, so みたい
            // came out 未対. 見たい stays reachable via the generated 〜たい forms.
            ("みたい", "みたい"),
            ("ですけど", "ですけど"),
            ("ですから", "ですから"),
            ("ですので", "ですので"),
            ("ですよね", "ですよね"),
            ("ですよ", "ですよ"),
            ("ですね", "ですね"),
            ("ですか", "ですか"),
            ("ますが", "ますが"),
            ("ますか", "ますか"),
            ("ますよ", "ますよ"),
            ("ますね", "ますね"),
            ("ください", "ください"),
            ("くださる", "くださる"),
            ("ております", "ております"),
            ("いたします", "いたします"),
            // Counter + か Particle ("何回か / 何人か / 何時間か") — the
            // approximate-quantity phrase. Without a direct entry the DP
            // merges 何回+か via Noun+Suffix reclass (か→化 5054) and the
            // surface becomes 何回化. Register these as high-freq Noun
            // compounds so the direct match beats the compound cartesian.
            ("なんかいか",   "何回か"),
            ("なんにんか",   "何人か"),
            ("なんにちか",   "何日か"),
            ("なんじかんか", "何時間か"),
            ("なんどか",     "何度か"),
            ("なんこか",     "何個か"),
            ("なんぼんか",   "何本か"),
            ("なんさつか",   "何冊か"),
            ("なんねんか",   "何年か"),
            ("なんかげつか", "何ヶ月か"),
            ("いくつか",     "いくつか"),
            ("いくらか",     "いくらか"),
            // Colloquial coordinating し ("〜だし、〜ですし") — IPADIC has
            // し only as a low-freq Particle (2158) buried under 市 5002 /
            // 氏 4646, so ですし segments as です+すし(寿司 4372)+... and
            // becomes "で鮨". Register the everyday compound forms so they
            // win the whole substring instead. だし alone is skipped: its
            // canonical noun reading is 出汁 (4201) / 山車 (4290), and a
            // 9000-freq hiragana entry would clobber that. だしね / だしよ /
            // だしよね are unambiguous colloquial forms and safe to boost.
            ("ですし", "ですし"),
            ("ですしね", "ですしね"),
            ("ですしよ", "ですしよ"),
            ("ですしよね", "ですしよね"),
            ("ですしから", "ですしから"),
            ("だしね", "だしね"),
            ("だしよ", "だしよ"),
            ("だしよね", "だしよね"),
        ];
        for &(reading, surface) in auxiliaries {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Auxiliary,
                frequency: 9000,
            });
        }

        // Common サ変動詞 compounds. IPADIC inflects these as noun+する, so
        // high-frequency short pieces (Adv こう, Noun 一滴…) often beat the
        // compound. Adding the verb form directly prevents over-segmentation.
        let sahen_compounds: &[(&str, &[&str])] = &[
            ("こうかいする", &["公開する", "後悔する", "航海する"]),
            ("かいしする", &["開始する"]),
            ("かいしゃする", &["解釈する"]),
        ];
        for &(reading, surfaces) in sahen_compounds {
            for (i, &surface) in surfaces.iter().enumerate() {
                self.add_entry(DictionaryEntry {
                    reading: reading.to_string(),
                    surface: surface.to_string(),
                    pos: PartOfSpeech::Verb,
                    frequency: 9000u32.saturating_sub(i as u32 * 100),
                });
            }
        }

        // Formulaic phrases (挨拶・定型句) that IPADIC decomposes into morphemes.
        // いってき = 一滴 (Noun, 6812) pulls the DP away from いって+き+ます.
        let formulaic: &[(&str, &str)] = &[
            ("いってきます", "行ってきます"),
            ("いってらっしゃい", "行ってらっしゃい"),
            ("おかえりなさい", "お帰りなさい"),
            ("おやすみなさい", "おやすみなさい"),
            // Obligation negation chain. IPADIC splits this into し+なければ+なら+ない
            // (5 morphemes); a single entry prevents the DP from fragmenting it.
            ("しなければならない", "しなければならない"),
            // Desiderative verbal forms. たい dominant POS=Noun (対,freq=5260);
            // かった dominant POS=Verb (勝った,freq=8678). Without compound entries
            // the DP splits たべ+たい and みた+かった rather than treating them as
            // single verbal complexes.
            ("たべたい", "食べたい"),
            ("みたかった", "見たかった"),
            // Explanatory ending 準体助詞の+コピュラです. IPADIC's Particle→Auxiliary
            // bigram (の→です) costs 6.287, while ので(Particle 8664)→す(Noun) is only
            // 3.500, so のです mis-segmented as ので+す(→素). A single Auxiliary entry
            // wins outright; Verb/Adj→Aux connection (1.789/3.837) keeps 〜のです natural.
            ("のです", "のです"),
        ];
        for &(reading, surface) in formulaic {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Auxiliary,
                frequency: 9000,
            });
        }

        // Passive / honorific auxiliary される and its conjugations. IPADIC carries
        // these only as freq-2 hiragana surfaces, so サ変名詞+される (登録される,
        // 削除される, 表示される…) loses badly: とうろくされて mis-segmented as
        // 当路(4378)+腐れて(くされて Verb 5694). A high-frequency Auxiliary entry wins;
        // Noun→Aux connection (3.469) keeps the サ変名詞 boundary natural.
        let sareru_aux: &[(&str, &str)] = &[
            ("される", "される"),
            ("されて", "されて"),
            ("された", "された"),
            ("されない", "されない"),
            ("されます", "されます"),
            ("されました", "されました"),
        ];
        for &(reading, surface) in sareru_aux {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Auxiliary,
                frequency: 8500,
            });
        }

        // サ変 する conjugation pieces that follow a サ変名詞 (投稿し / 確認して /
        // 実行した). IPADIC ships no Verb entry for bare し at all (only 市
        // Noun 5002 / 氏 Suffix 4646), and して / した sit at Verb 3846 under
        // 仕手 4378 / 舌 4274. So とうこうし became とう+こうし → 塔公司,
        // かくにんし fused as Noun+Suffix → 確認氏, and とうこうして lost to
        // とう+こうして (Conjunction) → 塔こうして. A Verb-dominant し also
        // keeps merge_affix_compounds from reclassing it as the 氏 Suffix
        // (Verb dominants are bunsetsu heads), while 市 / 氏 stay reachable
        // as runner-up candidates. Same approach as the します family override.
        for &(reading, freq) in SAHEN_SURU_ENTRIES {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: reading.to_string(),
                pos: PartOfSpeech::Verb,
                frequency: freq,
            });
        }

        // Godan さ-row verb past/te forms. IPADIC tags 話し / 出し / 探し only
        // under 連用形, and the standard compound generator emits た/て from
        // 連用形 for ichidan verbs only (five-dan さ has an identical stem but
        // no 連用タ接続 row in Verb.csv). As a result the auto-generated dict
        // contains 話します but no 話した / 話して — user typing はなした
        // used to reach only 話し手 (Noun) via segmentation.
        //
        // Frequencies are set high enough (≥ 8000) to survive segmentation:
        // the DP's user_scorer boost multiplies learned はなし|話 selections
        // by 10 (see engine::start_conversion), so a 3-char split cost easily
        // beats a 4-char single-unit match at freq ≤ 6500. 8500 puts single
        // unit cost at −35.2 vs split ≈ −35.0, keeping 話して as the top hit
        // for typical learning histories.
        //
        // Each row lists a base reading and every kanji surface that shares it.
        let godan_su_verbs: &[(&str, &[&str], u32)] = &[
            ("はなす",     &["話す"],                     8500),
            ("だす",       &["出す"],                     8500),
            ("かす",       &["貸す"],                     8000),
            ("おす",       &["押す"],                     8000),
            ("けす",       &["消す"],                     8000),
            ("なおす",     &["直す", "治す"],             8000),
            ("おこす",     &["起こす"],                   8000),
            ("うごかす",   &["動かす"],                   8000),
            ("おとす",     &["落とす"],                   8000),
            ("わたす",     &["渡す"],                     8000),
            ("さがす",     &["探す", "捜す"],             8500),
            ("しめす",     &["示す"],                     8000),
            ("うつす",     &["移す", "写す", "映す"],     8000),
            ("とおす",     &["通す"],                     8000),
            ("かえす",     &["返す"],                     8000),
            ("もどす",     &["戻す"],                     8000),
            ("まわす",     &["回す"],                     8000),
            ("ふやす",     &["増やす"],                   7500),
            ("へらす",     &["減らす"],                   7500),
            ("さす",       &["差す", "指す", "刺す"],     8000),
            ("かくす",     &["隠す"],                     7500),
            ("よごす",     &["汚す"],                     7500),
            ("あらわす",   &["表す", "現す"],             7500),
            ("たす",       &["足す"],                     7500),
            ("いかす",     &["生かす"],                   7500),
            ("あます",     &["余す"],                     7500),
            ("うながす",   &["促す"],                     7500),
            ("ためす",     &["試す"],                     8000),
            ("のこす",     &["残す"],                     8000),
            ("こわす",     &["壊す"],                     8000),
            ("たおす",     &["倒す"],                     7500),
            ("ころす",     &["殺す"],                     7500),
            ("なくす",     &["無くす", "亡くす"],         7500),
        ];
        const SU_TAILS: &[(&str, &str)] = &[
            ("した", "した"),
            ("して", "して"),
            ("している", "している"),
            ("しています", "しています"),
            ("していた", "していた"),
            ("していない", "していない"),
            ("しません", "しません"),  // negative polite
        ];
        for &(reading, surfaces, base_freq) in godan_su_verbs {
            let read_stem_len = reading.len() - 'す'.len_utf8();
            let read_stem = &reading[..read_stem_len];
            for &(read_suf, surf_suf) in SU_TAILS {
                let r = format!("{}{}", read_stem, read_suf);
                for (i, surf) in surfaces.iter().enumerate() {
                    let surf_stem_len = surf.len() - 'す'.len_utf8();
                    let surf_stem = &surf[..surf_stem_len];
                    self.add_entry(DictionaryEntry {
                        reading: r.clone(),
                        surface: format!("{}{}", surf_stem, surf_suf),
                        pos: PartOfSpeech::Verb,
                        frequency: base_freq.saturating_sub(i as u32 * 50),
                    });
                }
            }
        }

        // Compound particles (格助詞連結) absent from IPADIC as single entries.
        // High frequency keeps them competitive against adjacent single-particle splits.
        let compound_particles: &[(&str, &str)] = &[
            ("には", "には"),
            // 格助詞 にして (これにして / 二十歳にして). Missing from IPADIC, so
            // lone にして segmented as にし(二死 7345)+て and surfaced 二死て.
            ("へは", "へは"),
            ("にも", "にも"),
            ("でも", "でも"),
            ("からも", "からも"),
            ("までも", "までも"),
        ];
        for &(reading, surface) in compound_particles {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Particle,
                frequency: 9200,
            });
        }

        // 格助詞 にして (これにして / 二十歳にして). Missing from IPADIC, so a
        // lone にして segmented as にし(二死 7345)+て and surfaced 二死て.
        // Kept at 5000 — enough to beat にし+て standalone, but below the
        // 9000 compound particles so なに+して (何して) is not split as な+にして.
        self.add_entry(DictionaryEntry {
            reading: "にして".to_string(),
            surface: "にして".to_string(),
            pos: PartOfSpeech::Particle,
            frequency: 5000,
        });

        // Compound nouns (慣用複合名詞) absent from IPADIC as single entries.
        let compound_nouns: &[(&str, &str)] = &[
            // 「目の前」: IPADIC splits as め(Noun)+の(Particle)+まえ(Noun).
            // Adding as a single Noun lets 「めのまえに」 = めのまえ+に (Particle).
            ("めのまえ", "目の前"),
            // 「桃のうち」: proverb phrase. IPADIC splits as もも+のうち (農地).
            // Single entry fixes the tail segment of すもももももももものうち.
            ("もものうち", "桃のうち"),
            // 〜値 (value) suffix compounds — IPADIC ships 値 with reading
            // ち as Suffix at freq 1, so 期待値 / 平均値 / 最大値 segment
            // as きたい+ち, へいきん+ち etc. and the ち slot resolves to
            // 血/知/治 by dict rank. Register the common IT/math compounds
            // directly so the DP short-circuits to the correct kanji.
            ("きたいち",       "期待値"),
            ("へいきんち",     "平均値"),
            ("さいだいち",     "最大値"),
            ("さいしょうち",   "最小値"),
            ("ぜったいち",     "絶対値"),
            ("すうち",         "数値"),
            ("しきべつち",     "識別値"),
            ("しきべつし",     "識別子"),
            ("ひょうじゅんち", "標準値"),
            ("じっそくち",     "実測値"),
            ("かんそくち",     "観測値"),
            ("しょきち",       "初期値"),
            ("こていち",       "固定値"),
            // Counter/measure + だけ ("〜件だけ / 〜人だけ / 〜個だけ" —
            // "only N of them"). Without a direct entry the Noun+Particle
            // cartesian for けんだけ still ranks 県 (7717) above 件 (3627)
            // for the left slot; the direct compound short-circuits that.
            ("けんだけ",       "件だけ"),
            ("にんだけ",       "人だけ"),
            ("こだけ",         "個だけ"),
            ("ほんだけ",       "本だけ"),
            ("だいだけ",       "台だけ"),
        ];
        for &(reading, surface) in compound_nouns {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Noun,
                frequency: 8000,
            });
        }

        // IT/tech katakana supplement — terms absent from IPADIC that cause
        // mis-segmentation or produce wrong kanji candidates.
        // Frequencies reflect typical input-method usage weight (8000 = common,
        // 7000 = moderately common, 6000 = less frequent but important).
        let katakana_it: &[(&str, &str, u32)] = &[
            // --- Infrastructure / DevOps ---
            ("どっかー",           "ドッカー",           8500), // Docker (ど+っ+かー without entry)
            ("くらうど",           "クラウド",           9000), // Cloud (くら=鞍, うど=独活 without entry)
            ("くーばーねてす",     "クーバーネテス",     7000), // Kubernetes
            ("くべるねてす",       "クベルネテス",       7000), // Kubernetes alt reading
            ("でぷろいめんと",     "デプロイメント",     7500), // Deployment
            ("くらすたー",         "クラスター",         8000), // Cluster
            ("みどるうぇあ",       "ミドルウェア",       7500), // Middleware
            // --- Development tools ---
            ("ふれーむわーく",     "フレームワーク",     8500), // Framework (フレーム+ワーク split)
            ("まいくろさーびす",   "マイクロサービス",   7500), // Microservice (マイクロ+サービス split)
            ("ぎっとはぶ",         "ギットハブ",         8000), // GitHub
            ("りびゅー",           "レビュー",           8500), // Review (りびゅー not in IPADIC)
            // --- AI / ML ---
            ("でぃーぷらーにんぐ", "ディープラーニング", 8000), // Deep Learning (broken without entry)
            // --- General IT ---
            ("くらいあんと",       "クライアント",       8500), // Client
            ("くえりー",           "クエリー",           8000), // Query
            ("えいぴーあい",       "API",                8000), // API
            ("すたーとあっぷ",     "スタートアップ",     7500), // Startup
            ("じゃば",             "ジャバ",             7500), // Java
        ];
        for &(reading, surface, freq) in katakana_it {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Noun,
                frequency: freq,
            });
        }

        // General Japanese supplement — common words/forms absent from IPADIC
        // that appeared in user dictionaries and are useful for all users.
        let general_supplement: &[(&str, &str, u32)] = &[
            // Common nouns / expressions
            ("かのうせい",   "可能性",       8500), // extremely common; IPADIC omits hiragana surface
            ("さいげんせい", "再現性",       7500), // IPADIC lacks the compound; 再+厳正 narrowly beat 再現+性
            ("ざんりょう",   "残量",         7500),
            ("きに",         "気に",         7500),
            // 気がする / 気がつく — without this the only whole きが entries are
            // rare 帰臥/起臥 (4424), so ようなきがします → ような帰臥します
            // (or よう+鳴き+がします) and 気+が never wins the DP.
            ("きが",         "気が",         7500),
            // 形式名詞 こと (〜すること / 〜なること) is written in hiragana;
            // IPADIC has no hiragana entry, so 事 (override 4700) topped it.
            // Kept just above 事 so 事 stays the second candidate.
            ("こと",         "こと",         4800),
            ("きょうどう",   "協働",         7500), // collaborative; IPADIC has 協同/共同 but not 協働
            ("とくのう",     "特濃",         7500), // e.g. 明治 特濃
            ("いしがま",     "石窯",         7500),
            ("にんにくのめ", "にんにくの芽", 7000),
            // Common verb/adj inflections missing as surface forms
            ("つくろう",   "作ろう",   7500), // volitional; 繕う(tsukurou) is a different word
            ("とろう",     "取ろう",   7500), // volitional; distinct from 徒労
            ("のこして",   "残して",   7500),
            ("よわく",     "弱く",     7500),
            ("いない",     "いない",   7300), // keep below 以内(7631) so 以内 still ranks first
            ("いなく",     "いなく",   7300),
            // 居る (補助動詞) + ない: keep the whole chain hiragana. Without
            // these いなかった splits as 異(Prefix)+なかった.
            ("いなければ", "いなければ", 7300),
            ("いなかった", "いなかった", 7300),
            // Internet slang
            ("わら",   "(笑)",  8000),
            // Additional katakana (general/IT)
            ("まいぐれーしょん", "マイグレーション", 7500),
            ("いれぎゅらー",     "イレギュラー",     7500),
            ("いんすとーら",     "インストーラ",     7500),
            ("おーとちゃーじ",   "オートチャージ",   7000),
            // General katakana (UI / web slang)
            ("あぷり",       "アプリ",       8500),
            ("すまほ",       "スマホ",       8500),
            ("れいあうと",   "レイアウト",   8500),
            ("えびでんす",   "エビデンス",   8000),
            ("りさいず",     "リサイズ",     8000),
            ("もーだる",     "モーダル",     7500),
            ("ぷろふ",       "プロフ",       7500),
            ("いんぷれ",     "インプレ",     7500),
            // Proper nouns / brand names commonly typed by general users
            ("いぼのいと",     "揖保乃糸",     8000),
            ("しゃうえっせん", "シャウエッセン", 8000),
            ("りすぺりどん",   "リスペリドン", 7500),
            ("さるたな",       "サルタナ",     7000),
            ("せたがやく",     "世田谷区",     7500),
            ("にっせき",       "日赤",         7500), // IPADIC has 日夕(2067) only
            ("かんさい",       "関西",         8000), // IPADIC top is 簡裁(5392)
            // General nouns missing from IPADIC as single entries
            ("いっぽん",   "一本",     8500), // IPADIC splits as いっ+ぽん
            ("げっしょ",   "月初",     8000),
            ("ばくすい",   "爆睡",     7500),
            ("さくじつ",   "昨日",     6000), // IPADIC has 朔日(4378); keep below きのう if any
            ("かれい",     "加齢",     6000), // IPADIC top is 華麗(5161)
            // Adjective stems — help segmentation when ~い/~く/~さ follows
            ("あたらし", "新し",   7000), // IPADIC has 新(Noun,1)
            ("おいし",   "美味し", 7500),
            ("すずし",   "涼し",   7000), // IPADIC has 生絹(4378)
            ("やさし",   "優し",   7000),
            // 2-char い-adjective stems — needed for 連用形 (~く) / 名詞形 (~さ) /
            // 否定形 (~くない) / 中止形 (~くて). Without these つよく → ツヨ+く
            // and 強 never surfaces (only つよかった group + つよい are in IPADIC
            // as whole forms; 連用形 family is missing).
            ("つよ",     "強",     7000), // IPADIC top is ツヨ Noun 3102
            // Verb forms / adverbials
            ("いれ",     "淹れ",   4000), // brew (tea/coffee); above IPADIC 入れ(3307)
            ("おそく",   "遅く",   7500),
            // 連用形 whole forms — the stem entry alone leaves つよくなる → つ+よく+なる
            // because よく Adverb (10294) is dense enough to swallow the middle
            // syllable in the DP. Adding the 3-char 連用形 gives DP a longer,
            // cheaper alternative that wins over the よく split.
            //
            // Same fix applied to a batch of common i-adjectives whose 連用形
            // (~く) / 中止形 (~くて) / 否定形 (~くない) / 名詞形 (~さ) are
            // similarly unreachable via segmentation — IPADIC picks
            // nonsense homographs (たかく→多角, はやく→破約, ひろく→秘録,
            // うれしく→売れ+市区, …) or bad splits (せまく→せ+まく,
            // ながく→な+がく, わかく→わ+かく, …). Whole-form entries at
            // 7500 win the DP cleanly. Adjectives whose ~く is already
            // reachable via 2-segment stem+く (あかく=赤+く, くろく=黒+く,
            // あたらしく=新し+く, …) are intentionally left off — the user
            // can still cycle to kana on the second segment.
            ("つよく",   "強く",   7500),
            ("つよくて", "強くて", 7500),
            ("つよくない", "強くない", 7500),
            ("つよさ",   "強さ",   7500),
            ("たかく",   "高く",   7500),
            ("たかくて", "高くて", 7500),
            ("たかくない", "高くない", 7500),
            ("はやく",   "早く",   7500),
            ("はやくて", "早くて", 7500),
            ("はやくない", "早くない", 7500),
            // 速い family (IPADIC has 速い Adj 5231 but ships no 速く/速さ);
            // freq 7300 keeps 早く as the DP-picked default while surfacing
            // 速く as the immediate runner-up so it is one cycle away.
            ("はやく",   "速く",   7300),
            ("はやくて", "速くて", 7300),
            ("はやくない", "速くない", 7300),
            ("はやさ",   "速さ",   7300),
            // 早さ (temporal earliness) at 7100 — 速さ (speed) is by far the
            // more common reading for はやさ in modern text, so 速さ stays top.
            ("はやさ",   "早さ",   7100),
            ("ひろく",   "広く",   7500),
            ("ひろくて", "広くて", 7500),
            ("ひろくない", "広くない", 7500),
            ("ひろさ",   "広さ",   7500),
            ("せまく",   "狭く",   7500),
            ("せまくて", "狭くて", 7500),
            ("せまくない", "狭くない", 7500),
            ("せまさ",   "狭さ",   7500),
            ("ながく",   "長く",   7500),
            ("ながくて", "長くて", 7500),
            ("ながくない", "長くない", 7500),
            ("ながさ",   "長さ",   7500),
            ("ひくく",   "低く",   7500),
            ("ひくくて", "低くて", 7500),
            ("ひくくない", "低くない", 7500),
            ("ひくさ",   "低さ",   7500),
            ("しろく",   "白く",   7500),
            ("しろくて", "白くて", 7500),
            ("しろくない", "白くない", 7500),
            ("しろさ",   "白さ",   7500),
            ("おもく",   "重く",   7500),
            ("おもくて", "重くて", 7500),
            ("おもくない", "重くない", 7500),
            ("おもさ",   "重さ",   7500),
            ("とおく",   "遠く",   7500),
            ("とおくて", "遠くて", 7500),
            ("とおくない", "遠くない", 7500),
            ("とおさ",   "遠さ",   7500),
            ("わかく",   "若く",   7500),
            ("わかくて", "若くて", 7500),
            ("わかくない", "若くない", 7500),
            ("わかさ",   "若さ",   7500),
            ("みじかく", "短く",   7500),
            ("みじかくて", "短くて", 7500),
            ("みじかくない", "短くない", 7500),
            ("みじかさ", "短さ",   7500),
            ("すごく",   "凄く",   7500),
            ("すごくて", "凄くて", 7500),
            ("すごくない", "凄くない", 7500),
            ("すごさ",   "凄さ",   7500),
            ("うれしく", "嬉しく", 7500),
            ("うれしくて", "嬉しくて", 7500),
            ("うれしくない", "嬉しくない", 7500),
            ("うれしさ", "嬉しさ", 7500),
            ("かなしく", "悲しく", 7500),
            ("かなしくて", "悲しくて", 7500),
            ("かなしくない", "悲しくない", 7500),
            ("かなしさ", "悲しさ", 7500),
            ("たのしく", "楽しく", 7500),
            ("たのしくて", "楽しくて", 7500),
            ("たのしくない", "楽しくない", 7500),
            ("たのしさ", "楽しさ", 7500),
            ("さびしく", "寂しく", 7500),
            ("さびしくて", "寂しくて", 7500),
            ("さびしくない", "寂しくない", 7500),
            ("さびしさ", "寂しさ", 7500),
            ("よろしく", "宜しく", 7500),
            ("ふるさ",   "古さ",   7500),
            // Noun-stem + さ derivations
            ("たかさ", "高さ", 8000),
            ("ふとさ", "太さ", 7500),
            // Common nouns absent from / mis-ranked in IPADIC, surfaced from user
            // dictionaries (registered because the default conversion was wrong).
            ("きどく",       "既読",   8000), // IPADIC top is 奇特(4371); 既読 absent
            ("おまたせ",     "お待たせ", 7500), // お待たせ(しました); absent
            ("けつりゅう",   "血流",   7000), // absent
            ("ぼうまんかん", "膨満感", 7000), // absent
            ("けんこうこつ", "肩甲骨", 7000), // IPADIC has only old-form 肩胛骨(胛) 4378
            ("ふかぼり",     "深掘り", 7000), // absent (business jargon 深掘りする)
        ];
        for &(reading, surface, freq) in general_supplement {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Noun,
                frequency: freq,
            });
        }

        // Box-drawing characters (罫線) — useful for text tables and diagrams.
        let keisen: &[(&str, &str)] = &[
            ("けいせん", "└"), ("けいせん", "┘"), ("けいせん", "┌"), ("けいせん", "┐"),
            ("けいせん", "─"), ("けいせん", "│"), ("けいせん", "┼"), ("けいせん", "├"),
            ("けいせん", "┤"), ("けいせん", "┬"), ("けいせん", "┴"), ("けいせん", "┗"),
            ("けいせん", "┛"), ("けいせん", "┏"), ("けいせん", "┓"), ("けいせん", "━"),
            ("けいせん", "┃"), ("けいせん", "╋"), ("けいせん", "┣"), ("けいせん", "┫"),
            ("けいせん", "┳"), ("けいせん", "┻"), ("けいせん", "┿"), ("けいせん", "┝"),
            ("けいせん", "┥"), ("けいせん", "┯"), ("けいせん", "┰"),
            ("けいせん", "┷"), ("けいせん", "┸"), ("けいせん", "╂"),
        ];
        for &(reading, surface) in keisen {
            self.add_entry(DictionaryEntry {
                reading: reading.to_string(),
                surface: surface.to_string(),
                pos: PartOfSpeech::Noun,
                frequency: 8000,
            });
        }
    }
}

/// Cost function for segmentation DP.
/// Lower cost = better.  The char_len multiplier makes longer words accumulate
/// more frequency benefit, while the +1.0 per-segment penalty discourages
/// excessive splitting.
/// True when `reading` is one of the common kana readings for the
/// existential-verb families (居る / 有る), covering the conjugation
/// paradigm used in modern Japanese narrative and dialogue. Used by
/// `split_particle_head_segments` to detect "…+に+existential" bunsetsu
/// chains that must NOT fuse a Particle-headed suffix (がまえ / がえり)
/// into a compound with the preceding noun.
fn is_existential_reading(reading: &str) -> bool {
    matches!(
        reading,
        // 居る family
        "いる" | "いた" | "いて" | "いない" | "いなかった" | "いれば"
        | "います" | "いました" | "いません" | "いませんでした"
        // 有る family
        | "ある" | "あった" | "あって" | "あれば"
        | "あります" | "ありました" | "ありません" | "ありませんでした"
        // ある-negative (adjective conjugation of ない)
        | "ない" | "なかった"
    )
}

fn segment_cost(char_len: usize, frequency: u32) -> f64 {
    (char_len as f64) * -(frequency as f64).ln() + 1.0
}

/// Katakana-dominant surface: contains at least one katakana codepoint and no
/// kanji. Both pure katakana (ツクる) and mixed kata+hiragana suffix (ツクった)
/// match; kanji+katakana mixes (e.g., 挿ハサむ, hypothetical) do not.
fn is_kata_dominant(surface: &str) -> bool {
    let mut has_kata = false;
    for c in surface.chars() {
        if is_kanji(c) {
            return false;
        }
        if is_katakana(c) {
            has_kata = true;
        }
    }
    has_kata
}

const VERB_BASE_KANA: &[char] = &['る', 'む', 'ぶ', 'く', 'ぐ', 'す', 'つ', 'う', 'ぬ'];

/// Extract (reading_stem, surface_stem, freq) tuples from PRIORITY_OVERRIDES
/// entries that describe kanji-preferred verb base forms. A stem is the base
/// reading/surface with its trailing verb-base kana dropped, so that
/// starts_with matching catches every inflection of the same family.
///
/// Entries with a reading shorter than 3 chars (e.g. あう, みる) are skipped —
/// a 1-char stem would over-match unrelated verbs. Non-verb overrides (nouns,
/// hiragana-only surfaces, etc.) are also skipped.
fn collect_verb_stems(
    overrides: &'static [(&'static str, &'static str, u32)],
) -> Vec<(&'static str, &'static str, u32)> {
    let mut out = Vec::new();
    for &(reading, surface, freq) in overrides {
        let reading_chars: Vec<char> = reading.chars().collect();
        // Guarded: len >= 3, so last() is always Some.
        let Some(&last) = reading_chars.last() else {
            continue;
        };
        if reading_chars.len() < 3 {
            continue;
        }
        if !VERB_BASE_KANA.contains(&last) {
            continue;
        }
        if !contains_kanji(surface) {
            continue;
        }
        let read_stem = &reading[..reading.len() - last.len_utf8()];
        // Trim the surface's trailing base kana if present (e.g., "見る" → "見",
        // "作る" → "作"); otherwise keep the whole surface.
        let surf_stem = match surface.chars().last() {
            Some(sc) if sc == last => &surface[..surface.len() - sc.len_utf8()],
            _ => surface,
        };
        out.push((read_stem, surf_stem, freq));
    }
    out
}

/// Read a dictionary JSON file and parse it into entries.
/// Returns a rich io::Error including file path, line/column, and a hint
/// when parsing fails (so users can fix manual edits without grepping logs).
fn read_and_parse_dict(path: &Path) -> io::Result<Vec<DictionaryEntry>> {
    let json = fs::read_to_string(path)?;
    parse_dict_json(&json).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "failed to parse {} at line {} col {}: {} \
                 (hint: check for trailing commas, missing brackets, or unescaped quotes)",
                path.display(),
                e.line(),
                e.column(),
                e
            ),
        )
    })
}

/// Parse a dictionary JSON string. Tries strict parsing first; on failure,
/// strips trailing commas (a common manual-edit mistake) and retries.
/// Returns the original strict error if both attempts fail.
fn parse_dict_json(json: &str) -> serde_json::Result<Vec<DictionaryEntry>> {
    match serde_json::from_str::<Vec<DictionaryEntry>>(json) {
        Ok(entries) => Ok(entries),
        Err(strict_err) => {
            let cleaned = strip_trailing_commas(json);
            match serde_json::from_str::<Vec<DictionaryEntry>>(&cleaned) {
                Ok(entries) => {
                    log::warn!(
                        "user dictionary JSON had a syntax error (likely a trailing comma); \
                         auto-recovered. original error: {}",
                        strict_err
                    );
                    Ok(entries)
                }
                Err(_) => Err(strict_err),
            }
        }
    }
}

/// Remove commas that appear immediately before `}` or `]` (with optional
/// intervening whitespace), preserving any commas that occur inside JSON
/// string literals.
fn strip_trailing_commas(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut in_string = false;
    let mut escape = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if escape {
            out.push(c);
            escape = false;
            i += 1;
            continue;
        }
        if in_string {
            if c == '\\' {
                out.push(c);
                escape = true;
                i += 1;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            out.push(c);
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a per-invocation temp directory keyed off the PID and a
    /// nanosecond-precision timestamp so parallel test processes never
    /// share the same path. Devin PR #7 [R3-11] flagged that fixed
    /// `bonolith_test_*` paths raced when two `cargo test` invocations
    /// ran the same binary concurrently.
    fn unique_temp_dir(prefix: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "{}_{}_{}",
            prefix,
            std::process::id(),
            stamp
        ))
    }

    #[test]
    fn builtin_dictionary_loads() {
        let dict = Dictionary::new();
        assert!(dict.len() > 100);
    }

    /// Regression: the `left_long` gate that re-opens Noun+Suffix affix
    /// compounds under a 3+ char head must NOT fuse across a real bunsetsu
    /// boundary whose tail is a predicate (よい / ある / いる …).
    ///
    /// The DP alone splits 「てんきがよい」 as [てんきが, よい] via the
    /// Noun+Particle merge path, but a modest learning boost on the
    /// `がよい → 通い` Suffix reading (~1 point, i.e. one prior selection)
    /// can flip the DP into picking [てんき, がよい] as 2 segs — at which
    /// point the affix-merge gate is what stands between the user and the
    /// wrong 天気通い surface. `tail_dominant_is_predicate` fires on よい
    /// (dominant 良い Adjective 9158) and keeps the veto engaged.
    ///
    /// The mirror case: まえ / えり are Noun-dominant despite having a
    /// Verb homograph in the same reading (舞え 4137 under 前 7397; 彫り
    /// 2160 under 衿 4283). The gate must still allow those compounds to
    /// fuse (基本+構え, 学校+帰り).
    #[test]
    fn affix_merge_gate_survives_learning_boost() {
        let dict = Dictionary::new();
        let boost = |reading: &str, _: &[&DictionaryEntry]| -> f64 {
            match reading {
                "がよい" | "がまえ" | "がえり" => 2.0,
                _ => 0.0,
            }
        };

        // Predicate tail: must stay split even under boost.
        for input in ["てんきがよい", "がっこうがよい"] {
            let segs = dict.segment_with_boost(input, boost);
            let surfaces: Vec<&str> =
                segs.iter().map(|s| s.candidates[0].surface.as_str()).collect();
            assert!(
                segs.len() >= 2,
                "{input} must not fuse into a single compound-noun \
                 segment: got {surfaces:?}"
            );
            for s in &segs {
                assert!(
                    !s.candidates[0].surface.contains("通い"),
                    "{input} must never produce 通い under the affix \
                     merge (would drop the natural よい predicate): \
                     got {:?}",
                    s.candidates[0].surface
                );
            }
        }

        // Noun-dominant tail: must fuse into the intended compound.
        for (input, want) in [
            ("きほんがまえ", "基本構え"),
            ("ぼうぎょがまえ", "防御構え"),
            ("ななめがまえ", "斜め構え"),
            ("がっこうがえり", "学校帰り"),
        ] {
            let segs = dict.segment_with_boost(input, boost);
            assert_eq!(
                segs.len(),
                1,
                "{input} must fuse into a single compound; got {:?}",
                segs.iter()
                    .map(|s| s.candidates[0].surface.as_str())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                segs[0].candidates[0].surface, want,
                "{input} top candidate should be {want}, got {}",
                segs[0].candidates[0].surface
            );
        }

        // Single-char tail sanity: 委員会 group must remain single-segment
        // (the gate exists to restore these) regardless of boost state.
        for (input, want) in [
            ("いいんかい", "委員会"),
            ("しんさいいんかい", "審査委員会"),
        ] {
            let segs = dict.segment_with_boost(input, boost);
            assert_eq!(segs.len(), 1, "{input}: {:?}", segs);
            assert_eq!(segs[0].candidates[0].surface, want);
        }
    }

    /// Regression: Adverb-dominant Suffix homographs (ばん → バン Adverb
    /// 8530 with 版 Suffix 3549) and Prefix-dominant trailing Suffix
    /// homographs (ちゅう → 駐 Prefix 4832 with 中 Suffix 3528 as the last
    /// segment, so no Prefix+Noun chain is possible) must reclass to
    /// Suffix and fuse into 最新版 / 限定版 / 会議中 / 期間中. But しん
    /// (Prefix 3979) followed by a Noun (斎院) still preserves its Prefix
    /// role so 技術的+審査委員会 keeps working — the next-after-right
    /// peek distinguishes the two cases (Devin PR #6 4th round).
    #[test]
    fn affix_merge_gate_promotes_suffix_at_tail() {
        let dict = Dictionary::new();
        // Unambiguous left readings: top-1 must be the intended compound.
        for (input, want) in [
            ("さいしんばん", "最新版"),
            ("げんていばん", "限定版"),
            ("かいぎちゅう", "会議中"),
        ] {
            let segs = dict.segment(input);
            assert_eq!(
                segs.len(),
                1,
                "{input} must fuse into a single compound; got {:?}",
                segs.iter()
                    .map(|s| s.candidates[0].surface.as_str())
                    .collect::<Vec<_>>()
            );
            let top_surface = &segs[0].candidates[0].surface;
            assert_eq!(
                top_surface, want,
                "{input}: top candidate should be {want}, got {top_surface}"
            );
        }

        // Ambiguous left reading (きかん → 期間 / 機関 / 器官 all valid):
        // the merge must fire and the Suffix-role right (中) must produce
        // the intended candidates, but which of 期間中 / 機関中 tops is a
        // ranking concern outside this test's scope.
        let segs = dict.segment("きかんちゅう");
        assert_eq!(segs.len(), 1);
        let surfaces: Vec<&str> = segs[0]
            .candidates
            .iter()
            .take(6)
            .map(|c| c.surface.as_str())
            .collect();
        assert!(
            surfaces.contains(&"期間中") && surfaces.contains(&"機関中"),
            "きかんちゅう must surface both 期間中 and 機関中 in the \
             top-6, got {surfaces:?}"
        );

        // Prefix chain preserved: しん between 技術的 and 斎院 must NOT
        // reclass to Suffix (would fuse into 技術的心 and strand 斎院).
        let segs = dict.segment("ぎじゅつてきしんさいいんかい");
        assert_eq!(
            segs.len(),
            2,
            "ぎじゅつてきしんさいいんかい must split as 技術的 + 審査委員会, \
             got {:?}",
            segs.iter()
                .map(|s| s.candidates[0].surface.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(segs[0].candidates[0].surface, "技術的");
        assert_eq!(segs[1].candidates[0].surface, "審査委員会");
    }

    /// Regression: Adjective-dominant right seg must NEVER reclass to a
    /// weak Suffix homograph, even under a long compound-noun head.
    /// きぶん+よい (よい dominant 良い Adjective 9158, Suffix 酔い 1542)
    /// used to fuse into 気分酔い before the Adjective was added to the
    /// early-block set; the natural bunsetsu boundary must survive
    /// (Devin PR #6 5th round #1).
    ///
    /// Regression: Prefix-dominant right seg must be preserved when the
    /// following segment is a predicate (Adjective / Verb), not only when
    /// it is a Noun / Prefix. Japanese prefixes like 超 modify Adjectives
    /// (超+面白い, 超+難しい) — treating that as a chainable next keeps
    /// the natural [映画, 超, 面白い] parse instead of fusing the first
    /// two into 映画町 (Devin PR #6 5th round #2).
    #[test]
    fn affix_merge_gate_respects_predicate_boundaries() {
        let dict = Dictionary::new();

        // きぶん + よい: must split, no 酔い fusion.
        let segs = dict.segment("きぶんよい");
        assert_eq!(
            segs.len(),
            2,
            "きぶんよい must split as [気分, 良い], got {:?}",
            segs.iter()
                .map(|s| s.candidates[0].surface.as_str())
                .collect::<Vec<_>>()
        );
        for s in &segs {
            assert!(
                !s.candidates[0].surface.contains("酔い"),
                "きぶんよい must never produce 酔い under affix merge; got {:?}",
                s.candidates[0].surface
            );
        }

        // えいが + ちょう + おもしろい: Prefix 超 modifies 面白い; must
        // stay 3 segments, no fusion into 映画町.
        let segs = dict.segment("えいがちょうおもしろい");
        assert_eq!(
            segs.len(),
            3,
            "えいがちょうおもしろい must split as [映画, 超, 面白い], got {:?}",
            segs.iter()
                .map(|s| s.candidates[0].surface.as_str())
                .collect::<Vec<_>>()
        );
        for s in &segs {
            assert!(
                !s.candidates[0].surface.contains("映画町"),
                "えいがちょうおもしろい must not fuse into 映画町; got {:?}",
                s.candidates[0].surface
            );
        }
    }

    /// Regression: the Adjective early-block must be freq-gated, not a
    /// blanket ban. しよう+ふか (ふか dominant 深 Adjective 6500, Suffix
    /// 不可 2473) needs to fuse into 使用不可 — a common compound-suffix
    /// pattern. きぶん+よい (よい dominant 良い Adjective 9158, Suffix
    /// 酔い 1542) must still split — 酔い is not a legitimate compound
    /// suffix in modern Japanese (Devin PR #6 6th round #1).
    ///
    /// Regression: the Prefix preservation must consider the Suffix
    /// homograph's strength when the next segment is a predicate. きかん
    /// +ちゅう+いそがしい must fuse the first two into 期間中 (Suffix 中
    /// 3528 is strong), while えいが+ちょう+おもしろい still preserves
    /// 超 as Prefix (Suffix 町 2029 is weak) (Devin PR #6 6th round #2).
    #[test]
    fn affix_merge_gate_freq_gates_predicate_protections() {
        let dict = Dictionary::new();

        // Adjective + strong Suffix homograph → fuse.
        for input in ["しようふか", "えつらんふか", "りようふか"] {
            let segs = dict.segment(input);
            assert_eq!(
                segs.len(),
                1,
                "{input} must fuse into a single Noun+Suffix compound; got {:?}",
                segs.iter()
                    .map(|s| s.candidates[0].surface.as_str())
                    .collect::<Vec<_>>()
            );
            assert!(
                segs[0].candidates.iter().any(|c| c.surface.ends_with("不可")),
                "{input}: expected a 不可-terminated compound in candidates, \
                 got top {:?}",
                segs[0].candidates[0].surface,
            );
        }

        // Adjective + weak Suffix homograph → stay split (round 5 guard).
        let segs = dict.segment("きぶんよい");
        assert_eq!(segs.len(), 2, "きぶんよい must stay split");
        for s in &segs {
            assert!(!s.candidates[0].surface.contains("酔い"));
        }

        // Prefix + strong Suffix homograph + Adj-next → fuse Noun+Suffix.
        for input in ["きかんちゅういそがしい", "かいぎちゅういそがしい"] {
            let segs = dict.segment(input);
            assert_eq!(
                segs.len(),
                2,
                "{input} must split as [<期間|会議>中, 忙しい]; got {:?}",
                segs.iter()
                    .map(|s| s.candidates[0].surface.as_str())
                    .collect::<Vec<_>>()
            );
            assert!(
                segs[0].candidates.iter().any(|c| c.surface.ends_with("中")),
                "{input}: first segment must include a 中-suffix compound",
            );
        }

        // Prefix + weak Suffix homograph + Adj-next → preserve Prefix
        // (round 5 guard).
        let segs = dict.segment("えいがちょうおもしろい");
        assert_eq!(segs.len(), 3, "えいがちょうおもしろい must stay 3 segments");
    }

    /// Regression: a 3+ char Particle-headed Suffix segment (がまえ /
    /// がえり) is structurally ambiguous — 基本+がまえ → 基本構え
    /// (compound) and 子供+が+前 (bunsetsu) look identical to the
    /// tokenizer. Devin PR #6 rounds 7-8 asked for opposite fixes on
    /// the same shape. The disambiguator (per user suggestion,
    /// 2026-08-31) is the trailing predicate class: an existential
    /// verb (居る / 有る / いる / ある) plus a locative particle (に /
    /// で) is a location predicate — "X is at Y" — and forces the
    /// bunsetsu split. Action-verb tails (する, 取る, …) keep the
    /// compound intact so 基本構えにする / 防御構えをとる still fuse.
    #[test]
    fn particle_headed_suffix_disambiguated_by_predicate_class() {
        let dict = Dictionary::new();

        // Bunsetsu case: (locative Particle + existential Verb) tail
        // forces split of the Particle-headed Suffix segment. Coverage
        // must include past / negative / polite conjugations — IPADIC
        // lists each as a distinct top surface (居た / いない → 以内
        // Noun 7631 / いました / あった / …), so a naive surface-only
        // whitelist misses them (Fable-5 bug_004).
        for input in [
            "こどもがまえにいる",
            "こうちょうがまえにいる",
            "しゃちょうがまえにいる",
            "ねこがまえにある",
            // Past / negative / polite forms — Fable-5 bug_004 coverage.
            "こどもがまえにいた",
            "こどもがまえにあった",
            "こどもがまえにいない",
            "こどもがまえにいました",
        ] {
            let segs = dict.segment(input);
            let surfaces: Vec<&str> = segs
                .iter()
                .map(|s| s.candidates[0].surface.as_str())
                .collect();
            assert!(
                !surfaces.iter().any(|s| s.contains("構え")),
                "{input}: existential-tail bunsetsu must NOT surface 構え; \
                 got {surfaces:?}"
            );
            assert!(
                segs.iter().any(|s| s
                    .candidates
                    .iter()
                    .any(|c| c.surface.contains("前"))),
                "{input}: expected 前 to appear as a segment surface; \
                 got {surfaces:?}"
            );
        }

        // Compound + action-verb tail: existential-verb rule does NOT
        // fire, so 基本構え / 防御構え remain fused.
        for (input, expected) in [
            ("きほんがまえ", "基本構え"),
            ("ぼうぎょがまえ", "防御構え"),
            ("きほんがまえにする", "基本構え"),
            ("ぼうぎょがまえをとる", "防御構え"),
        ] {
            let segs = dict.segment(input);
            assert!(
                segs[0].candidates[0].surface.starts_with(expected),
                "{input}: expected first segment to start with {expected}; \
                 got {:?}",
                segs[0].candidates[0].surface,
            );
        }

        // Tail-predicate split (Adjective/Verb tail) still fires for
        // がよい etc. because Adjectives are unambiguous predicates.
        let segs = dict.segment("がっこうがよい");
        let surfaces: Vec<&str> = segs
            .iter()
            .map(|s| s.candidates[0].surface.as_str())
            .collect();
        assert!(
            !surfaces.iter().any(|s| s.contains("通い")),
            "がっこうがよい must not fuse into a 通い compound; got {surfaces:?}",
        );
    }

    #[test]
    fn lookup_common_words() {
        let dict = Dictionary::new();

        let results = dict.lookup("きょう");
        assert!(!results.is_empty());
        assert_eq!(results[0].surface, "今日"); // highest frequency
    }

    #[test]
    fn priority_overrides_promote_everyday_words() {
        let dict = Dictionary::new();
        // Each buried everyday word must now top its homophone group; the
        // formerly-winning rare/abstract/literary surface must rank below it.
        for (reading, expected) in [
            // nouns
            ("みち", "道"), // beats 未知
            ("うみ", "海"), // beats 生み/膿/産み
            ("め", "目"),   // beats 眼/海布
            ("かわ", "川"),   // beats 皮
            ("かみ", "髪"),   // beats 加味
            ("りょうり", "料理"), // beats 良吏
            ("かぎ", "鍵"),   // beats 鈎
            ("ひと", "人"),   // beats 匪徒/費途
            ("じしょ", "辞書"), // beats 字書/自署/地所
            ("どうさ", "動作"), // beats 同左
            ("しよう", "使用"), // beats 至要 (archaic literary compound)
            // verbs
            ("みる", "見る"),     // beats 海松/水松
            ("いのる", "祈る"),   // beats 祷る
            ("およぐ", "泳ぐ"),   // beats 游ぐ
            ("とじる", "閉じる"), // beats 綴じる
            ("つくる", "作る"),   // beats 創る/造る
            ("あう", "会う"),     // beats 遭う/遇う
            ("さがす", "探す"),   // beats 捜す
        ] {
            let results = dict.lookup(reading);
            assert_eq!(
                results.first().map(|e| e.surface.as_str()),
                Some(expected),
                "expected {expected} to top the {reading} group, got {:?}",
                results.iter().take(3).map(|e| &e.surface).collect::<Vec<_>>(),
            );
        }
        // 形式名詞 こと leads in hiragana; 事 is next, above 古都/糊塗/殊/琴.
        let koto: Vec<&str> = dict.lookup("こと").iter().map(|e| e.surface.as_str()).collect();
        assert_eq!(&koto[..2], &["こと", "事"], "{koto:?}");
        // Context-dependent pairs are intentionally NOT force-ordered here —
        // the LLM decides these from context.
        let ame = dict.lookup("あめ");
        assert_eq!(ame.first().map(|e| e.surface.as_str()), Some("雨"));
    }

    #[test]
    fn verb_inflection_prefers_kanji_over_katakana() {
        // Every conjugated form of an override-listed verb family should top
        // its group with the kanji surface, and its emphatic-katakana variant
        // (IPADIC ships ツクった / サガした / トジた at 14–15K freq) must not.
        let dict = Dictionary::new();
        let cases: &[(&str, &str)] = &[
            // 作る family (godan ら, 促音便)
            ("つくった", "作った"),
            ("つくって", "作って"),
            ("つくっている", "作っている"),
            ("つくっています", "作っています"),
            ("つくります", "作ります"),
            ("つくりました", "作りました"),
            ("つくられる", "作られる"),
            // 探す family (godan さ) — past/te forms live in load_symbol_entries;
            // polite forms come from the generator.
            ("さがした", "探した"),
            ("さがして", "探して"),
            ("さがしている", "探している"),
            ("さがします", "探します"),
            // 泳ぐ family (godan が, イ音便 → 泳いだ/泳いで)
            ("およいだ", "泳いだ"),
            ("およいで", "泳いで"),
            ("およぎます", "泳ぎます"),
            // 閉じる family (ichidan)
            ("とじた", "閉じた"),
            ("とじて", "閉じて"),
            ("とじます", "閉じます"),
            // 祈る family (godan ら)
            ("いのった", "祈った"),
            ("いのって", "祈って"),
            ("いのります", "祈ります"),
        ];
        for &(reading, expected) in cases {
            let results = dict.lookup(reading);
            assert_eq!(
                results.first().map(|e| e.surface.as_str()),
                Some(expected),
                "expected {expected} to top {reading}; top-5: {:?}",
                results.iter().take(5).map(|e| e.surface.as_str()).collect::<Vec<_>>(),
            );
            // The kata variant, if present, must rank below every kanji form.
            let kata_pos = results
                .iter()
                .position(|e| is_kata_dominant(&e.surface));
            let last_kanji_pos = results
                .iter()
                .enumerate()
                .filter(|(_, e)| contains_kanji(&e.surface))
                .map(|(i, _)| i)
                .max();
            if let (Some(k), Some(last_k)) = (kata_pos, last_kanji_pos) {
                assert!(
                    k > last_k,
                    "kata variant ranked at {k}, expected after all kanji forms (last at {last_k}) for {reading}",
                );
            }
        }
    }

    #[test]
    fn value_and_counter_compounds_short_circuit_dp() {
        // Regression: きたいち used to segment as きたい+ち (奇態+血) and
        // けんだけ merged Noun+Suffix into 県+岳 (min 2574). Direct
        // compound entries in compound_nouns short-circuit both.
        let dict = Dictionary::new();
        for &(reading, expected_top) in &[
            ("きたいち", "期待値"),
            ("へいきんち", "平均値"),
            ("さいだいち", "最大値"),
            ("しきべつし", "識別子"),
            ("けんだけ", "件だけ"),
            ("にんだけ", "人だけ"),
        ] {
            let segs = dict.segment(reading);
            let joined: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
            assert_eq!(joined, vec![reading], "{reading} should merge to one seg");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch");
        }
    }

    #[test]
    fn counter_plus_ka_is_particle_not_suffix() {
        // Regression: なんかいか used to segment as one merged 何回化
        // because か→化 Suffix (5054) triggers Noun+Suffix reclass on
        // 何回+か. Direct dict entries for the common counter+か phrases
        // let the DP short-circuit that merge and produce 何回か.
        let dict = Dictionary::new();
        for &(reading, expected_top) in &[
            ("なんかいか", "何回か"),
            ("なんにんか", "何人か"),
            ("なんじかんか", "何時間か"),
            ("いくつか", "いくつか"),
        ] {
            let segs = dict.segment(reading);
            let joined: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
            assert_eq!(joined, vec![reading], "{reading} should merge into one seg");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch");
        }
    }

    #[test]
    fn monogaki_stays_particle_split_in_context() {
        // Regression: ものがきに inside a sentence used to fuse into
        // Noun+Suffix compound (物書きに) even though the natural parse is
        // もの+が+き+に. IPADIC bumps がき→書き (Suffix 4400) above 餓鬼
        // (Noun 4353) via PRIORITY_OVERRIDES, so the DP treats がき as one
        // Suffix and the affix merge glues もの onto it. split_particle_
        // head_segments breaks がき back into が+き before the merge runs.
        let dict = Dictionary::new();
        for reading in ["ものがきになる", "まわりのものがきになる"] {
            let segs = dict.segment(reading);
            let joined: Vec<&str> =
                segs.iter().map(|s| s.reading.as_str()).collect();
            assert!(
                joined.iter().all(|r| !r.contains("ものがき")),
                "{reading}: no segment should contain ものがき, got {joined:?}",
            );
            // ものが and きに should each be a segment (Noun+Particle bunsetsu).
            assert!(
                joined.contains(&"ものが") && joined.contains(&"きに"),
                "{reading}: expected ものが/きに bunsetsu, got {joined:?}",
            );
        }
    }

    #[test]
    fn everyday_two_char_nouns_survive_particle_head_split() {
        // Regression (bug_list_fable_5_review_2026-08-28 #1): the
        // Particle-head gate over-fired on any 2-char reading whose
        // first kana was a strong Particle (と/に/は/の …), shredding
        // にく→に+苦, はし→は+市, とき→と+気, とち→と+血 and — once
        // the orphaned tail fused with the next Particle via Noun+
        // Particle merge — dropping 肉/橋/時/土地 from every parse.
        // The dominant-POS gate keeps these Noun-dominant segments
        // intact; only tail-Suffix-dominant readings (がき) still split.
        let dict = Dictionary::new();
        for (reading, want_substring) in [
            ("にくをたべる", "肉"),
            ("はしをわたる", "橋"),
            ("ときがきた", "時"),
            ("とちをかう", "土地"),
            ("のどがいたい", "喉"),
            ("にわをみる", "庭"),
        ] {
            let segs = dict.segment(reading);
            let joined: Vec<&str> =
                segs.iter().map(|s| s.reading.as_str()).collect();
            // The critical property is *reachability*: the correct
            // content-word kanji must live somewhere in some segment's
            // candidate list. Before the fix the wrong segmentation
            // dropped 肉/橋/時/土地/喉/庭 from every parse. Which slot
            // it occupies is a separate ranking concern.
            let mut reachable = false;
            for s in &segs {
                if s.candidates.iter().any(|e| e.surface.contains(want_substring)) {
                    reachable = true;
                    break;
                }
            }
            assert!(
                reachable,
                "{reading}: expected {want_substring:?} to be reachable \
                 in some segment's candidates, got segments {joined:?}",
            );
        }
    }

    #[test]
    fn common_noun_kata_capped_below_kanji() {
        // IPADIC ships モノ (3302) above 物 (3248) and コト (2795) above
        // 事 (1188). Extending the kata cap to Nouns keeps them in the
        // candidate list but never above the canonical kanji form.
        let dict = Dictionary::new();
        for &(reading, wrong_kata_top) in &[
            ("もの", "モノ"),
            ("こと", "コト"),
            ("とき", "トキ"),
        ] {
            let top = dict.lookup(reading).first().map(|e| e.surface.to_string());
            assert_ne!(
                top.as_deref(),
                Some(wrong_kata_top),
                "{reading}: {wrong_kata_top} should not top",
            );
        }
    }

    #[test]
    fn desushi_stays_hiragana_conjunction() {
        // Regression: ですしね used to segment as です+すし(寿司)+ね and
        // display "で鮨ね". The colloquial coordinator し is an IPADIC
        // Particle at freq 2158 — buried under 市/氏/寿司 — so the DP
        // preferred the 2-char noun over the 1-char particle. Add explicit
        // hiragana compound entries for the common ですし/だし forms.
        let dict = Dictionary::new();
        for &(reading, expected_top) in &[
            ("ですし", "ですし"),
            ("ですしね", "ですしね"),
            ("ですしよ", "ですしよ"),
            ("ですしよね", "ですしよね"),
            ("だしね", "だしね"),
            ("だしよ", "だしよ"),
        ] {
            let segs = dict.segment(reading);
            let joined: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
            assert_eq!(
                joined,
                vec![reading],
                "{reading} should stay one segment"
            );
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch");
        }
        // だし alone stays ambiguous (dashi / 山車 / 出汁) — the compound
        // entry we skipped must NOT hijack it.
        let segs = dict.segment("だし");
        let top = segs[0].candidates.first().map(|e| e.surface.as_str());
        assert_ne!(top, Some("だし"), "だし alone must not top as hiragana");
    }

    /// Top-1 surfaces of every segment, concatenated.
    fn top1_text(dict: &Dictionary, reading: &str) -> String {
        dict.segment(reading)
            .iter()
            .map(|s| {
                s.candidates
                    .first()
                    .map_or(s.reading.clone(), |e| e.surface.clone())
            })
            .collect()
    }

    /// Every kanji い-adjective gets a generated 連用形 family, not only the
    /// hand-listed ones: にぶく used to shred into に+ぶ+く because IPADIC
    /// ships 鈍い/鈍かった but no 鈍く.
    #[test]
    fn generated_i_adjective_renyou_forms() {
        let dict = Dictionary::new();
        for (reading, want) in [
            ("にぶく", "鈍く"),
            ("にぶくなる", "鈍くなる"),
            ("にぶくて", "鈍くて"),
            ("にぶさ", "鈍さ"),
            ("まずく", "不味く"),
            ("ぬるくない", "温くない"),
        ] {
            assert_eq!(top1_text(&dict, reading), want, "{reading}");
        }
        // Hand-tuned entries are not duplicated by the generator.
        let tsuyoku = dict.lookup("つよく");
        assert_eq!(tsuyoku.iter().filter(|e| e.surface == "強く").count(), 1);
        // 1-kana stems are skipped (よく adverb / 行く must not be shadowed).
        assert!(!dict.has_entry("よく", "良く") || dict.lookup("よく")[0].surface == "よく");
        assert_eq!(dict.lookup("いく")[0].surface, "行く");
        // 〜いい compounds conjugate through よい: no 格好いく / 格好いさ.
        assert!(!dict.has_entry("かっこういく", "格好いく"));
        assert!(!dict.has_entry("かっこういさ", "格好いさ"));
    }

    /// 気がする: the only whole きが entries used to be rare 帰臥/起臥, so
    /// ようなきがします became ような帰臥します / よう鳴きがします.
    #[test]
    fn ki_ga_suru_idiom() {
        let dict = Dictionary::new();
        // ような vs 様な is settled at the engine layer (surface adjustment);
        // here only the 気が part matters.
        let t = top1_text(&dict, "ようなきがします");
        assert!(t.ends_with("な気がします"), "{t}");
        assert_eq!(top1_text(&dict, "そんなきがする"), "そんな気がする");
    }

    /// A 連用形 (細く) cannot modify a noun, so ほそく before a noun must be
    /// read as 補足 even though 細く has the higher frequency.
    #[test]
    fn adj_renyou_does_not_modify_noun() {
        let dict = Dictionary::new();
        assert_eq!(top1_text(&dict, "ほそくせつめい"), "補足説明");
        assert_eq!(top1_text(&dict, "ほそく"), "細く");
        assert_eq!(top1_text(&dict, "にぶくなった"), "鈍くなった");
    }

    /// 〜たい forms are generated from each verb's 〜ます entry; before,
    /// only 食べたい existed and いきたい came out 胃奇態 / 行き帯.
    #[test]
    fn generated_verb_desiderative_forms() {
        let dict = Dictionary::new();
        for (reading, want) in [
            ("いきたい", "行きたい"),
            ("はやくいきたい", "早く行きたい"),
            ("かいたい", "買いたい"),
            ("あいたい", "会いたい"),
            ("かきたくない", "書きたくない"),
            ("たべたかった", "食べたかった"),
            ("みたい", "みたい"),
        ] {
            assert_eq!(top1_text(&dict, reading), want, "{reading}");
        }
        assert!(dict.has_entry("みたい", "見たい"));
    }

    /// 連体化 の attaches to the following noun: ちかくのみせ used to parse
    /// as 近く+のみ+畝. 副助詞 のみ must still work where it belongs.
    #[test]
    fn no_attaches_to_following_noun() {
        let dict = Dictionary::new();
        assert_eq!(top1_text(&dict, "ちかくのみせ"), "近くの店");
        assert_eq!(top1_text(&dict, "ちかくのこうえん"), "近くの公園");
        assert_eq!(top1_text(&dict, "わたしのめ"), "私の目");
        assert_eq!(top1_text(&dict, "かいいんのみにゅうじょう"), "会員のみ入場");
        assert_eq!(top1_text(&dict, "これのみ"), "これのみ");
    }

    /// A Noun+Particle bunsetsu must not get Noun+Noun alternatives that
    /// swallow the particle: はなしがある came out 花滋賀ある.
    #[test]
    fn noun_particle_merge_skips_compound_probe() {
        let dict = Dictionary::new();
        assert_eq!(top1_text(&dict, "はなしがある"), "話がある");
        assert_eq!(top1_text(&dict, "はなしがあります"), "話があります");
    }

    /// 否定の助動詞 ない is hiragana, and 一段/カ変 negatives are whole words:
    /// いなければ was い+無ければ, たべない was 給べ+無い, みなければ was
    /// 未+無ければ.
    #[test]
    fn negative_auxiliary_is_hiragana() {
        let dict = Dictionary::new();
        for (reading, want) in [
            ("いなければ", "いなければ"),
            ("いなかった", "いなかった"),
            ("しなければ", "しなければ"),
            ("なければ", "なければ"),
            ("たべない", "食べない"),
            ("たべなければ", "食べなければ"),
            ("みなければ", "見なければ"),
            ("こなければ", "来なければ"),
            ("こない", "来ない"),
            ("ねない", "寝ない"),
        ] {
            assert_eq!(top1_text(&dict, reading), want, "{reading}");
        }
        // 無い stays reachable (お金が無い).
        assert!(dict.has_entry("ない", "無い"));
        // 五段 verbs get no bogus 連用形+ない (書きない).
        assert!(!dict.has_entry("かきない", "書きない"));
    }

    /// A verb in 連体形 modifies the following noun: になることを was
    /// に+鳴子+と+を, よんだほん was ４+駄本, みるひと was 水松+人.
    #[test]
    fn verb_rentai_modifies_noun() {
        let dict = Dictionary::new();
        for (reading, want) in [
            ("になることを", "になることを"),
            ("いくことを", "行くことを"),
            ("よんだほん", "読んだ本"),
            ("みるひと", "見る人"),
            ("しんぶんをよむひと", "新聞を読む人"),
        ] {
            assert_eq!(top1_text(&dict, reading), want, "{reading}");
        }
        // The kana よう override must not lift the Verb よう (酔う) into a
        // 連体形 head: ようなきがします must keep 気が.
        let t = top1_text(&dict, "ようなきがします");
        assert!(t.ends_with("な気がします"), "{t}");
    }

    /// Everyday adjective over IPADIC's rarer homograph (永い).
    #[test]
    fn nagai_prefers_long() {
        let dict = Dictionary::new();
        assert_eq!(top1_text(&dict, "ほそくながい"), "細く長い");
        assert_eq!(top1_text(&dict, "ながいはなし"), "長い話");
        assert_eq!(top1_text(&dict, "らくごのはなし"), "落語の話");
        assert_eq!(top1_text(&dict, "はながさく"), "花が咲く");
        assert_eq!(top1_text(&dict, "はながさいた"), "花が咲いた");
        assert_eq!(top1_text(&dict, "さくらがさく"), "桜が咲く");
        assert_eq!(top1_text(&dict, "さくをこえる"), "柵を越える");
        // 名詞形 〜さ is a Noun, so the DP can't take は+長さ(Adj) paths.
        assert!(dict.lookup("にぶさ").iter().all(|e| e.pos == PartOfSpeech::Noun));
    }

    #[test]
    fn sahen_noun_plus_suru_pieces() {
        // Regression (user report): サ変名詞 + し / して / した converted as
        // 塔公司 / 塔こうして / 確認氏. IPADIC has no Verb し at all and
        // buries して / した under 仕手 / 舌, so the DP preferred 2+2 noun
        // splits or fused し as the 氏 Suffix.
        let dict = Dictionary::new();
        for &(reading, want) in &[
            ("とうこうし", "投稿し"),
            ("とうこうした", "投稿した"),
            ("とうこうして", "投稿して"),
            ("とうこうしたら", "投稿したら"),
            ("かくにんし", "確認し"),
            ("じっこうし", "実行し"),
            ("ていしゅつし", "提出し"),
            ("さくじょし", "削除し"),
            ("べんきょうしてる", "勉強してる"),
        ] {
            assert_eq!(top1_text(&dict, reading), want, "{reading}");
        }
        // Lone し defaults to hiragana; 市 / 氏 stay reachable.
        let segs = dict.segment("し");
        let surfaces: Vec<&str> = segs[0].candidates.iter().map(|e| e.surface.as_str()).collect();
        assert_eq!(surfaces.first(), Some(&"し"));
        assert!(surfaces.contains(&"市") && surfaces.contains(&"氏"), "{surfaces:?}");
        // 公司 demotion must not disturb the everyday こうし readings.
        assert_eq!(top1_text(&dict, "こうし"), "行使");
    }

    #[test]
    fn noun_shi_keeps_honorific_and_city_reachable() {
        // CodeRabbit PR #17: making し Verb-dominant stopped Noun+Suffix
        // fusion, so 田中+し / 千葉+し stayed split with 氏 / 市 only on a
        // separate し segment. Noun + bare し is now one bunsetsu whose
        // candidates interleave <noun>し / <noun>氏 / <noun>市.
        let dict = Dictionary::new();
        for &(reading, default, alts) in &[
            ("たなかし", "田中し", &["田中氏", "田中市"][..]),
            ("ちばし", "千葉し", &["千葉氏", "千葉市"][..]),
            ("とうこうし", "投稿し", &["投稿氏", "投稿市"][..]),
        ] {
            let segs = dict.segment(reading);
            assert_eq!(segs.len(), 1, "{reading} should be one bunsetsu: {segs:?}");
            let surfaces: Vec<&str> =
                segs[0].candidates.iter().map(|e| e.surface.as_str()).collect();
            assert_eq!(surfaces.first(), Some(&default), "{reading}: {surfaces:?}");
            assert_eq!(&surfaces[1..3], alts, "{reading}: {surfaces:?}");
        }
        // Inflected する forms are untouched: still noun + して, no 氏 variant.
        let segs = dict.segment("とうこうして");
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[1].reading, "して");
    }

    #[test]
    fn nishite_is_particle_not_nishi_plus_te() {
        // Regression (user report): にして → 二死て (にし Noun + て), and
        // これにして surfaced 凝れにして (これ's imperative-Verb homograph
        // 凝れ leaking into the Noun+Particle Cartesian product).
        let dict = Dictionary::new();
        assert_eq!(top1_text(&dict, "にして"), "にして");
        assert_eq!(top1_text(&dict, "これにして"), "これにして");
        for reading in ["これにして", "これにする", "これにしてください"] {
            for seg in dict.segment(reading) {
                for c in &seg.candidates {
                    assert!(
                        !c.surface.contains("凝れ") && !c.surface.contains("梱れ"),
                        "{reading}: verb homograph leaked into {:?}",
                        c.surface
                    );
                }
            }
        }
        // The lower-freq にして particle must not split なに+して as な+にして.
        let segs: Vec<String> = dict.segment("なにして").into_iter().map(|s| s.reading).collect();
        assert_eq!(segs, vec!["なに", "して"]);
    }

    #[test]
    fn shimasu_survives_masu_learning_boost() {
        // Real-world regression: once the user records ます|ます (score 0.228),
        // the DP for お願いします starts splitting します into し+ます — the
        // ×10 boost cuts split cost by 2.28 and edges out the base freq-7000
        // します Verb entry. The affix-compound merge then pulls お願い+し
        // into a Noun+Suffix compound and the top surface becomes お願い市.
        // PRIORITY_OVERRIDES bumps します-family to 9000-9500 so the single
        // unit stays comfortably below the boosted split.
        let dict = Dictionary::new();
        let scores: std::collections::HashMap<(&str, &str), f64> = [
            (("ます", "ます"), 0.228),
            (("さい", "再"), 0.455),
        ]
        .into_iter()
        .collect();
        let boost = |r: &str, entries: &[&DictionaryEntry]| {
            if r.chars().count() <= 1 {
                return 0.0;
            }
            let mut best = 0.0_f64;
            for e in entries {
                if let Some(&s) = scores.get(&(r, e.surface.as_str())) {
                    best = best.max(s);
                }
            }
            best * 10.0
        };
        for reading in ["おねがいします", "さいかくにんをおねがいします"] {
            let segs = dict.segment_with_boost(reading, boost);
            let joined: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
            assert!(
                joined.iter().any(|r| *r == "します"),
                "expected します to stay as a single segment for {reading}, got {joined:?}",
            );
            for s in &segs {
                if s.reading == "します" {
                    assert_eq!(
                        s.candidates.first().map(|e| e.surface.as_str()),
                        Some("します"),
                        "expected します top for the します segment",
                    );
                }
            }
        }
    }

    #[test]
    fn affix_merge_survives_user_scorer_boost() {
        // Real-world regression: a user with さい|再 (3 uses) and かん|感 (1)
        // in their learning history saw the DP pick なんじ+かん (汝感) and
        // さいかく+にん (才覚人) — the desired 何時間 / 再確認 didn't even
        // appear in the candidate list. probe_2piece_alternatives now
        // enumerates the alternate split so the intended compound is
        // reachable.
        let dict = Dictionary::new();
        let scores: std::collections::HashMap<(&str, &str), f64> = [
            (("さい", "再"), 0.455),
            (("なん", "なん"), 0.365),
            (("なん", "何"), 0.228),
            (("にん", "人"), 0.228),
            (("かん", "感"), 0.228),
            (("かん", "間"), 0.228),
        ]
        .into_iter()
        .collect();
        for &(reading, expected_top) in &[
            ("なんじかん", "何時間"),
            ("さいかくにん", "再確認"),
            ("なんにん", "何人"),
        ] {
            let segs = dict.segment_with_boost(reading, |r, entries| {
                if r.chars().count() <= 1 {
                    return 0.0;
                }
                let mut best = 0.0_f64;
                for e in entries {
                    if let Some(&s) = scores.get(&(r, e.surface.as_str())) {
                        best = best.max(s);
                    }
                }
                best * 10.0
            });
            assert_eq!(segs.len(), 1, "{reading} should be a single merged segment");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch under learned boost");
        }
    }

    #[test]
    fn affix_merge_reclassifies_particle_homograph_as_suffix() {
        // Regression for readings whose right-side dominant candidate is a
        // Particle but a strong Suffix homograph exists (か→化 5054 vs か
        // Particle 7424). Without effective_right_merge_pos the merge fired
        // as Noun+Particle → 政治+か (hiragana), instead of Noun+Suffix →
        // 政治化 (kanji).
        let dict = Dictionary::new();
        for &(reading, expected_top) in &[
            ("せいじか", "政治化"),
            ("かっせいか", "活性化"),
            ("じつようか", "実用化"),
            ("じどうか", "自動化"),
            ("みんしゅか", "民主化"),
            ("せんもんか", "専門化"),
        ] {
            let segs = dict.segment(reading);
            assert_eq!(segs.len(), 1, "{reading} should merge to a single segment, got {segs:?}");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch");
            // The 家 alternative must still be discoverable within top-5
            // (widened cartesian keeps the long-tail Suffix homograph).
            let has_ka_ie = segs[0].candidates.iter().any(|e| e.surface.ends_with('家'));
            assert!(has_ka_ie, "{reading}: expected 家 form in candidate list");
        }
    }

    #[test]
    fn affix_merge_reclassifies_noun_homograph_as_suffix() {
        // にん→人 Suffix (1859) is buried under 忍 Noun (4206) as dominant.
        // Without the ≥1500 suffix threshold, なん+にん stayed two segments.
        let dict = Dictionary::new();
        for &(reading, expected_top) in &[
            ("なんにん", "何人"),
            ("なんじかん", "何時間"),
        ] {
            let segs = dict.segment(reading);
            assert_eq!(segs.len(), 1, "{reading} should merge to a single segment, got {segs:?}");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch");
        }
    }

    #[test]
    fn affix_merge_reclassifies_prefix_homograph() {
        // さい dominant is 際 Noun (4950); 再 Prefix (4213) needs
        // effective_left_merge_pos to enable the Prefix+Noun merge for
        // 再確認. Similarly for ふ (歩 vs 不), み (未 already dominant).
        let dict = Dictionary::new();
        for &(reading, expected_top) in &[
            ("さいかくにん", "再確認"),
            ("ふかのう", "不可能"),
            ("ひこうかい", "非公開"),
            ("むかんけい", "無関係"),
            ("みかくにん", "未確認"),
        ] {
            let segs = dict.segment(reading);
            assert_eq!(segs.len(), 1, "{reading} should merge to a single segment, got {segs:?}");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(top, Some(expected_top), "{reading} top mismatch");
        }
    }

    #[test]
    fn godan_su_verb_survives_learned_split_boost() {
        // Regression for the case that surfaced during install-and-test: the
        // user had recorded a はなし|話 selection (~3 times), so the DP's
        // ×10 boost pushed the はなし+て split cost below the single-unit
        // はなして match, and 話し手 (Noun 4378) reappeared as top. The
        // supplement's 8000+ base freq must keep the single unit winning.
        let dict = Dictionary::new();
        for &(reading, expected) in &[
            ("はなして", "話して"),
            ("はなした", "話した"),
            ("だして", "出して"),
            ("さがして", "探して"),
        ] {
            let segs = dict.segment_with_boost(reading, |r, entries| {
                if r.chars().count() <= 1 { return 0.0; }
                let mut best = 0.0_f64;
                for e in entries {
                    if r.len() == reading.len() - 'て'.len_utf8()
                        && contains_kanji(&e.surface)
                    {
                        best = best.max(0.455);
                    }
                }
                best * 10.0
            });
            assert_eq!(segs.len(), 1, "{reading} should stay a single segment");
            let top = segs[0].candidates.first().map(|e| e.surface.as_str());
            assert_eq!(
                top,
                Some(expected),
                "expected {expected} top for {reading} even under a learned split boost, got {:?}",
                top,
            );
        }
    }

    #[test]
    fn canonical_katakana_verb_stays_on_top() {
        // Loanword verbs whose canonical form is katakana (サボる, ダブる, ググる)
        // have no kanji competitor, so the demotion path must NOT touch them.
        let dict = Dictionary::new();
        for &(reading, expected) in &[
            ("さぼった", "サボった"),
            ("さぼって", "サボって"),
            ("だぶった", "ダブった"),
        ] {
            let top = dict.lookup(reading).first().map(|e| e.surface.to_string());
            assert_eq!(
                top.as_deref(),
                Some(expected),
                "expected {expected} to remain top for {reading}, got {:?}",
                top,
            );
        }
    }

    #[test]
    fn lookup_emoji() {
        let dict = Dictionary::new();

        let results = dict.lookup("えがお");
        let surfaces: Vec<&str> = results.iter().map(|e| e.surface.as_str()).collect();
        assert!(surfaces.contains(&"😊"), "Expected 😊 in results for えがお: {:?}", surfaces);

        let results = dict.lookup("ねこ");
        let surfaces: Vec<&str> = results.iter().map(|e| e.surface.as_str()).collect();
        assert!(surfaces.contains(&"🐱"), "Expected 🐱 in results for ねこ: {:?}", surfaces);

        // Emoji should have lower frequency than regular words
        let emoji = results.iter().find(|e| e.surface == "🐱").unwrap();
        assert!(emoji.frequency <= 500);
    }

    #[test]
    fn lookup_particles() {
        let dict = Dictionary::new();

        let results = dict.lookup("は");
        assert!(!results.is_empty());
        assert_eq!(results[0].pos, PartOfSpeech::Particle);
    }

    #[test]
    fn lookup_miss() {
        let dict = Dictionary::new();
        let results = dict.lookup("zzz");
        assert!(results.is_empty());
    }

    /// Regression: a symbol shortcut must not outrank a common homophone word.
    /// At base freq 8000, した→↓ beat 舌/下/した; lowering it (like emoji) keeps
    /// the arrow reachable without clobbering the word.
    #[test]
    fn symbol_shortcut_ranks_below_common_word() {
        let dict = Dictionary::new();
        let shita = dict.lookup("した");
        let arrow = shita.iter().find(|e| e.surface == "↓").map_or(0, |e| e.frequency);
        let top_word = shita
            .iter()
            .filter(|e| !matches!(e.surface.as_str(), "↓" | "⇓"))
            .map(|e| e.frequency)
            .max()
            .unwrap_or(0);
        assert!(
            top_word > arrow,
            "↓ ({arrow}) must rank below the top した word ({top_word})",
        );
    }

    /// Regression: 書き (compound tail: 下書き/落書き) is far commoner as input
    /// than 餓鬼; the override lifts it above 餓鬼 so がき defaults to 書き and the
    /// Noun+Suffix compound merge fires.
    #[test]
    fn gaki_kaki_outranks_gaki_demon_and_merges() {
        let dict = Dictionary::new();
        let gaki = dict.lookup("がき");
        let kaki = gaki.iter().find(|e| e.surface == "書き").map_or(0, |e| e.frequency);
        let demon = gaki.iter().find(|e| e.surface == "餓鬼").map_or(0, |e| e.frequency);
        assert!(kaki > demon, "書き ({kaki}) must outrank 餓鬼 ({demon})");

        // The compound suffix must merge into one bunsetsu, not split off 餓鬼.
        for (input, want) in [("したがき", "下書き"), ("らくがき", "落書き")] {
            let segs = dict.segment(input);
            assert_eq!(segs.len(), 1, "{input} should be one bunsetsu, got {:?}",
                       segs.iter().map(|s| &s.reading).collect::<Vec<_>>());
            let top = segs[0]
                .candidates
                .iter()
                .max_by_key(|e| e.frequency)
                .map(|e| e.surface.as_str())
                .unwrap_or("");
            assert_eq!(top, want, "{input} top candidate should be {want}");
        }
    }

    /// Regression: a heavily-learned short word (けん→件) must not fragment a
    /// longer compound it is a prefix of. Before the fix, the learning boost on
    /// けん let the DP split けんさく(検索) into 件＋柵, so "けんさくになります"
    /// rendered as 件柵になります even though "けんさく" alone stayed 検索.
    #[test]
    fn learned_prefix_does_not_fragment_longer_compound() {
        let dict = Dictionary::new();
        // Mimic production user learning: けん→件 selected several times. The
        // boost mirrors the engine closure (×10, single-char segments skipped).
        let boost = |reading: &str, entries: &[&DictionaryEntry]| -> f64 {
            if reading.chars().count() <= 1 {
                return 0.0;
            }
            let learned = reading == "けん"
                && entries.iter().any(|e| e.surface == "件");
            // ln(1+4)/ln(1+20) ≈ 0.53 — four selections of けん→件.
            if learned { 0.53 * 10.0 } else { 0.0 }
        };
        for input in ["けんさく", "けんさくになります"] {
            let segs = dict.segment_with_boost(input, &boost);
            let top = segs[0]
                .candidates
                .first()
                .map(|e| e.surface.as_str())
                .unwrap_or("");
            assert!(
                top.starts_with("検索"),
                "{input}: first bunsetsu should stay 検索, got {:?} ({})",
                segs.iter().map(|s| &s.reading).collect::<Vec<_>>(),
                top,
            );
        }
    }

    #[test]
    fn lookup_multiple_candidates() {
        let dict = Dictionary::new();

        // あめ should have multiple candidates including 雨
        let results = dict.lookup("あめ");
        assert!(results.len() >= 2);
        let surfaces: Vec<&str> = results.iter().map(|e| e.surface.as_str()).collect();
        assert!(surfaces.contains(&"雨"));
    }

    #[test]
    fn prefix_lookup_basic() {
        let dict = Dictionary::new();

        let results = dict.prefix_lookup("きょう");
        // Should include きょう (今日, 京) and きょうと (京都) and きょねん etc.
        let surfaces: Vec<&str> = results.iter().map(|e| e.surface.as_str()).collect();
        assert!(surfaces.contains(&"今日"));
        assert!(surfaces.contains(&"京都"));
    }

    #[test]
    fn common_prefix_search_basic() {
        let dict = Dictionary::new();

        let results = dict.common_prefix_search("きょうは");
        // Should find entries for き (木/気) and きょう (今日/京)
        assert!(results.len() >= 2);
    }

    #[test]
    fn segmentation_basic() {
        let dict = Dictionary::new();

        let segments = dict.segment("きょうはいいてんきです");
        let words: Vec<&str> = segments.iter().map(|s| s.reading.as_str()).collect();

        // Noun+Particle merge: きょう+は → きょうは (bunsetsu unit)
        assert_eq!(words, vec!["きょうは", "いい", "てんき", "です"]);
    }

    #[test]
    fn segmentation_with_candidates() {
        let dict = Dictionary::new();

        let segments = dict.segment("きょうはいいてんきです");
        // Noun+Particle merge produces きょうは; candidates are Cartesian 今日×は
        let kyou_seg = segments.iter().find(|s| s.reading == "きょうは").unwrap();
        let surfaces: Vec<&str> = kyou_seg.candidates.iter().map(|e| e.surface.as_str()).collect();
        assert!(surfaces.contains(&"今日は"), "expected 今日は in {:?}", surfaces);
    }

    /// Regression: ところ must offer 所 (everyday "place") as its top dictionary
    /// candidate, not the rare 野老 (3755, a plant / uncommon surname) that buried
    /// 所 (1685). PRIORITY_OVERRIDES lifts 所 to 4200.
    #[test]
    fn tokoro_defaults_to_tokoro_place() {
        let dict = Dictionary::new();
        let compounds = &dict.segment("ところ")[0].candidates;
        assert_eq!(
            compounds.first().map(|e| e.surface.as_str()),
            Some("所"),
            "got {:?}",
            compounds.iter().map(|e| e.surface.as_str()).take(3).collect::<Vec<_>>(),
        );
    }

    /// Regression: つぎは must default to 次+は, not the archaic single word 継歯
    /// (4378) nor 継ぎ (3957, which outranked 次 3508). Noun+Particle merge makes
    /// つぎは one bunsetsu whose Cartesian candidates are frequency-ordered; the
    /// PRIORITY_OVERRIDES (次→4400, 継歯/継端→1500) must put 次は first.
    #[test]
    fn segmentation_tsugiha_defaults_to_next() {
        let dict = Dictionary::new();
        let segs = dict.segment("つぎは");
        assert_eq!(segs.len(), 1, "つぎは should be one bunsetsu, got {:?}",
            segs.iter().map(|s| s.reading.as_str()).collect::<Vec<_>>());
        let top = segs[0].candidates.first().map(|e| e.surface.as_str());
        assert_eq!(top, Some("次は"), "top candidate should be 次は, got {:?}",
            segs[0].candidates.iter().map(|e| e.surface.as_str()).take(5).collect::<Vec<_>>());
    }

    /// Regression: おねがいします must segment as お願い+します, not 尾根(おね 4435)+
    /// 害します (がいします Verb 5772, whose 5-char length bonus beat お願い 3459 once
    /// します was pulled in). PRIORITY_OVERRIDES raises お願い to 5800.
    #[test]
    fn segmentation_onegaishimasu() {
        let dict = Dictionary::new();
        let segs = dict.segment("おねがいします");
        let readings: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
        assert_eq!(readings, vec!["おねがい", "します"], "got {:?}", readings);
        assert_eq!(
            segs[0].candidates.first().map(|e| e.surface.as_str()),
            Some("お願い"),
        );
    }

    #[test]
    fn segmentation_unknown_word() {
        let dict = Dictionary::new();

        // ぱぴぷ is not in the dictionary — should be single-char segments
        let segments = dict.segment("ぱぴぷ");
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0].reading, "ぱ");
    }

    #[test]
    fn add_entry_runtime() {
        let mut dict = Dictionary::new();
        let count_before = dict.len();

        dict.add_entry(DictionaryEntry {
            reading: "てすと".to_string(),
            surface: "テスト".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 8000,
        });

        assert_eq!(dict.len(), count_before + 1);
        let results = dict.lookup("てすと");
        assert_eq!(results[0].surface, "テスト");
    }

    /// Regression [17]: the dict-management dialog used to hold a
    /// snapshot of user_entries at dialog-open time, then apply
    /// delete/edit by index onto that stale vec and push the mutated
    /// snapshot back through `replace_user_entries`. Any word registered
    /// between "show list" and "confirm delete" was clobbered by the
    /// replay of the pre-registration snapshot. The fix re-fetches
    /// `user_entries()` under the write lock at apply time and applies
    /// by (reading, surface) identity. This test locks in that pattern:
    /// a concurrent add survives an identity-based delete.
    #[test]
    fn identity_based_delete_preserves_concurrent_add() {
        let mut dict = Dictionary::new();
        let user_start = dict.user_start;
        let entry = |r: &str, s: &str| DictionaryEntry {
            reading: r.to_string(),
            surface: s.to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 8000,
        };
        dict.add_entry(entry("あ", "A"));
        dict.add_entry(entry("い", "B"));
        dict.add_entry(entry("う", "C"));
        // Dialog opens and snapshots — for display only.
        let _dialog_snapshot: Vec<DictionaryEntry> = dict.user_entries().to_vec();
        // Concurrent register while dialog is still open.
        dict.add_entry(entry("え", "D"));
        // Apply "delete B" the fixed way: re-fetch live entries, drop
        // by identity, push back through replace_user_entries.
        let mut live: Vec<DictionaryEntry> = dict.user_entries().to_vec();
        let before = live.len();
        live.retain(|e| !(e.reading == "い" && e.surface == "B"));
        assert_eq!(live.len(), before - 1);
        dict.replace_user_entries(live);
        // D must survive.
        let surfaces: Vec<String> = dict
            .user_entries()
            .iter()
            .map(|e| e.surface.clone())
            .collect();
        assert_eq!(surfaces, vec!["A", "C", "D"]);
        // Built-in entries are still intact (user_start unchanged).
        assert_eq!(dict.user_start, user_start);
    }

    #[test]
    fn sync_and_load_via_store() {
        let dir = std::env::temp_dir().join("bonolith_test_dict_sync");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(DictStore::open(&dir.join("dict.sqlite")).unwrap());

        let mut dict = Dictionary::new();
        dict.attach_store(store.clone());
        let builtin_count = dict.len();
        dict.add_entry(DictionaryEntry {
            reading: "くろーど".to_string(),
            surface: "クロード".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 5000,
        });
        assert_eq!(dict.len(), builtin_count + 1);
        dict.sync_user_entries_to_store().unwrap();

        let mut dict2 = Dictionary::new();
        dict2.attach_store(store);
        let loaded = dict2.load_from_store().unwrap();
        assert_eq!(loaded, 1);
        let results = dict2.lookup("くろーど");
        assert_eq!(results[0].surface, "クロード");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_and_import() {
        let dir = std::env::temp_dir().join("bonolith_test_export_import");
        let path = dir.join("export.json");

        let mut dict = Dictionary::new();
        dict.add_entry(DictionaryEntry {
            reading: "らすと".to_string(),
            surface: "Rust".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 7000,
        });

        // Export all
        dict.export(&path).unwrap();

        // Import into a fresh dictionary — builtin entries should be skipped as duplicates
        let mut dict2 = Dictionary::new();
        let added = dict2.import(&path).unwrap();
        assert_eq!(added, 1); // only the user entry should be new
        let results = dict2.lookup("らすと");
        assert_eq!(results[0].surface, "Rust");

        // Import again — no duplicates
        let added2 = dict2.import(&path).unwrap();
        assert_eq!(added2, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_trailing_commas_basic_array_and_object() {
        let input = r#"[{"a":1,"b":2,},]"#;
        assert_eq!(strip_trailing_commas(input), r#"[{"a":1,"b":2}]"#);
    }

    #[test]
    fn strip_trailing_commas_with_whitespace() {
        let input = "[\n  1,\n  2,\n]\n";
        assert_eq!(strip_trailing_commas(input), "[\n  1,\n  2\n]\n");
    }

    #[test]
    fn strip_trailing_commas_preserves_string_content() {
        let input = r#"{"a":"b,]","c":1,}"#;
        assert_eq!(strip_trailing_commas(input), r#"{"a":"b,]","c":1}"#);
    }

    #[test]
    fn strip_trailing_commas_handles_escaped_quote_in_string() {
        let input = r#"{"a":"x\",y","b":2,}"#;
        assert_eq!(strip_trailing_commas(input), r#"{"a":"x\",y","b":2}"#);
    }

    #[test]
    fn import_tolerates_trailing_comma() {
        let dir = std::env::temp_dir().join("bonolith_test_trailing_comma");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("import.json");
        // Use clearly-unique surfaces so they're not deduped against builtin.
        let json = r#"[
  {"reading":"てすとよみ","surface":"𩸽𠮷𠮟","pos":"Noun","frequency":100},
  {"reading":"てすとよみ","surface":"𩸽𠮷𠮟2","pos":"Noun","frequency":200},
]"#;
        std::fs::write(&path, json).unwrap();

        let mut dict = Dictionary::new();
        let n = dict.import(&path).unwrap();
        assert_eq!(n, 2);
        assert_eq!(dict.lookup("てすとよみ").len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_error_includes_path_and_hint() {
        let dir = std::env::temp_dir().join("bonolith_test_bad_json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("import.json");
        std::fs::write(&path, r#"[{"reading":"x","surface":"y","#).unwrap();

        let mut dict = Dictionary::new();
        let err = dict.import(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(path.to_str().unwrap()), "msg should include path: {}", msg);
        assert!(msg.contains("hint:"), "msg should include hint: {}", msg);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn segmentation_common_words() {
        let dict = Dictionary::new();

        // Common compound words must not be split into short fragments,
        // both standalone and in-context (with particles/verbs following)
        let test_cases: &[(&str, &[&str])] = &[
            ("りょうかい", &["りょうかい"]),
            ("かんりょう", &["かんりょう"]),
            ("じゅんばん", &["じゅんばん"]),
            ("しょうがい", &["しょうがい"]),
            ("りょうかいしました", &["りょうかい", "しました"]),
            ("りょうかいです", &["りょうかい", "です"]),
            ("かんりょうした", &["かんりょう", "した"]),
            ("かんりょうです", &["かんりょう", "です"]),
            ("じゅんばんに", &["じゅんばんに"]),
            ("じゅんばんです", &["じゅんばん", "です"]),
            ("しょうがいがある", &["しょうがいが", "ある"]),
            ("しょうがいです", &["しょうがい", "です"]),
        ];
        for (input, expected) in test_cases {
            let segments = dict.segment(input);
            let words: Vec<&str> = segments.iter().map(|s| s.reading.as_str()).collect();
            assert_eq!(&words, expected, "Failed for input: {}", input);
        }
    }

    #[test]
    fn segmentation_toukyou() {
        let dict = Dictionary::new();

        let segments = dict.segment("とうきょうにいく");
        let words: Vec<&str> = segments.iter().map(|s| s.reading.as_str()).collect();
        // Noun+Particle merge: とうきょう+に → とうきょうに (bunsetsu unit)
        assert_eq!(words, vec!["とうきょうに", "いく"]);
    }

    #[test]
    fn segmentation_katakana_coverage() {
        let dict = Dictionary::new();
        let tests: &[(&str, &[&str])] = &[
            ("さーばー",         &["さーばー"]),
            ("でーたべーす",     &["でーたべーす"]),
            ("ふれーむわーく",   &["ふれーむわーく"]),
            ("らいぶらりー",     &["らいぶらりー"]),
            ("こんてなー",       &["こんてなー"]),
            ("どっかー",         &["どっかー"]),
            ("くらうど",         &["くらうど"]),
            ("えんどぽいんと",   &["えんどぽいんと"]),
            ("りくえすと",       &["りくえすと"]),
            ("れすぽんす",       &["れすぽんす"]),
            ("でぃーぷらーにんぐ", &["でぃーぷらーにんぐ"]),
            ("あるごりずむ",     &["あるごりずむ"]),
            ("きゃっしゅ",       &["きゃっしゅ"]),
            ("でぷろい",         &["でぷろい"]),
            ("まいくろさーびす", &["まいくろさーびす"]),
        ];
        let mut failures = 0;
        for &(input, expected) in tests {
            let segs: Vec<String> = dict.segment(input).iter().map(|s| s.reading.clone()).collect();
            let top: Vec<String> = dict.segment(input).iter().map(|s| {
                s.candidates.first().map(|c| c.surface.clone()).unwrap_or("?".into())
            }).collect();
            let pass = segs.iter().map(|s| s.as_str()).collect::<Vec<_>>() == expected;
            if !pass {
                failures += 1;
                eprintln!("FAIL {:20} → {:?}  (top={:?})", input, segs, top);
            } else {
                eprintln!("pass {:20} → {:?}", input, top);
            }
        }
        assert_eq!(failures, 0, "{failures} katakana cases failed");
    }

    #[test]
    fn general_supplement_coverage() {
        let dict = Dictionary::new();
        // Verify each entry promoted from user dict to builtin appears as a
        // top-ranked candidate so it is safe to remove from the user dict.
        let cases: &[(&str, &str)] = &[
            ("かのうせい",   "可能性"),
            ("ざんりょう",   "残量"),
            ("きょうどう",   "協働"),
            ("つくろう",     "作ろう"),
            ("とろう",       "取ろう"),
            ("のこして",     "残して"),
            ("よわく",       "弱く"),
            ("いなく",       "いなく"),
            ("とくのう",     "特濃"),
            ("いしがま",     "石窯"),
            ("にんにくのめ", "にんにくの芽"),
            ("わら",         "(笑)"),
            ("まいぐれーしょん", "マイグレーション"),
            ("いれぎゅらー",     "イレギュラー"),
            ("いんすとーら",     "インストーラ"),
            ("おーとちゃーじ",   "オートチャージ"),
            ("けいせん",     "┌"),
            // Promoted from user_dict (2026-06-04 batch)
            ("あぷり",       "アプリ"),
            ("すまほ",       "スマホ"),
            ("れいあうと",   "レイアウト"),
            ("えびでんす",   "エビデンス"),
            ("りさいず",     "リサイズ"),
            ("もーだる",     "モーダル"),
            ("ぷろふ",       "プロフ"),
            ("いんぷれ",     "インプレ"),
            ("いぼのいと",     "揖保乃糸"),
            ("しゃうえっせん", "シャウエッセン"),
            ("りすぺりどん",   "リスペリドン"),
            ("さるたな",       "サルタナ"),
            ("せたがやく",     "世田谷区"),
            ("にっせき",       "日赤"),
            ("かんさい",       "関西"),
            ("いっぽん",   "一本"),
            ("げっしょ",   "月初"),
            ("ばくすい",   "爆睡"),
            ("さくじつ",   "昨日"),
            ("かれい",     "加齢"),
            ("あたらし",   "新し"),
            ("おいし",     "美味し"),
            ("すずし",     "涼し"),
            ("やさし",     "優し"),
            ("いれ",       "淹れ"),
            ("おそく",     "遅く"),
            ("つよ",       "強"),
            ("つよく",     "強く"),
            ("つよくて",   "強くて"),
            ("つよくない", "強くない"),
            ("つよさ",     "強さ"),
            ("たかく",     "高く"),
            ("たかくない", "高くない"),
            ("たかさ",     "高さ"),
            ("はやく",     "早く"),
            ("ひろく",     "広く"),
            ("ひろさ",     "広さ"),
            ("せまく",     "狭く"),
            ("ながく",     "長く"),
            ("ながさ",     "長さ"),
            ("ひくく",     "低く"),
            ("しろく",     "白く"),
            ("おもく",     "重く"),
            ("おもさ",     "重さ"),
            ("とおく",     "遠く"),
            ("わかく",     "若く"),
            ("わかさ",     "若さ"),
            ("みじかく",   "短く"),
            ("すごく",     "凄く"),
            ("うれしく",   "嬉しく"),
            ("うれしさ",   "嬉しさ"),
            ("かなしく",   "悲しく"),
            ("たのしく",   "楽しく"),
            ("たのしさ",   "楽しさ"),
            ("さびしく",   "寂しく"),
            ("よろしく",   "宜しく"),
            ("ふるさ",     "古さ"),
            ("ふとさ",     "太さ"),
            ("くらっかー", "🎉"),
        ];
        let mut failures = 0;
        for &(reading, expected_surface) in cases {
            let segs = dict.segment(reading);
            let all_surfaces: Vec<&str> = segs.iter()
                .flat_map(|s| s.candidates.iter().map(|c| c.surface.as_str()))
                .collect();
            if !all_surfaces.contains(&expected_surface) {
                failures += 1;
                eprintln!("FAIL {reading:20}: expected {expected_surface:?} in candidates {all_surfaces:?}");
            } else {
                eprintln!("pass {reading:20} → {expected_surface}");
            }
        }
        assert_eq!(failures, 0, "{failures} supplement entries missing from candidates");
    }

    /// Table-driven coverage: every listed i-adjective family MUST have
    /// all four standard conjugations (~く / ~くて / ~くない / ~さ)
    /// reachable via `segment()`. Unlike `general_supplement_coverage`
    /// which enumerates registered entries, this test enumerates the
    /// *expected* coverage set — so a missing form (e.g. Devin PR #3's
    /// gap "はやさ→早さ / ひくさ→低さ / しろさ→白さ / とおさ→遠さ /
    /// みじかさ→短さ / すごさ→凄さ") fails automatically the moment
    /// a family is added to the list without the matching supplement
    /// entries.
    ///
    /// Add a family here whenever you add a new i-adjective batch; keep
    /// it out only for adjectives with genuinely irregular coverage
    /// (よろし: 名詞形「宜しさ」は非自然、~くない も 現代語で稀).
    #[test]
    fn i_adjective_conjugation_coverage() {
        let dict = Dictionary::new();
        // (stem_reading, stem_surface). Kanji column is the primary
        // surface; secondary surfaces (早/速 both for はや) are checked
        // via `secondary_forms` below.
        let families: &[(&str, &str)] = &[
            ("つよ",   "強"),
            ("たか",   "高"),
            ("はや",   "早"),
            ("ひろ",   "広"),
            ("せま",   "狭"),
            ("なが",   "長"),
            ("ひく",   "低"),
            ("しろ",   "白"),
            ("おも",   "重"),
            ("とお",   "遠"),
            ("わか",   "若"),
            ("みじか", "短"),
            ("すご",   "凄"),
            ("うれし", "嬉し"),
            ("かなし", "悲し"),
            ("たのし", "楽し"),
            ("さびし", "寂し"),
        ];
        // (suffix_reading, suffix_surface): the four standard forms.
        let forms: &[(&str, &str)] = &[
            ("く",     "く"),
            ("くて",   "くて"),
            ("くない", "くない"),
            ("さ",     "さ"),
        ];
        // Secondary surface families that must also appear (adjacent
        // homograph readings that IPADIC lists as a distinct Adjective):
        // for はや, 速い は 別語なので 連用形/名詞形 も 速く/速さ で
        // 到達可能でなければならない。
        let secondary: &[(&str, &str)] = &[
            ("はや", "速"),
        ];
        let mut failures: Vec<(String, String)> = Vec::new();
        let check = |stem_r: &str, stem_s: &str, failures: &mut Vec<(String, String)>| {
            for &(suf_r, suf_s) in forms {
                let reading = format!("{stem_r}{suf_r}");
                let expected = format!("{stem_s}{suf_s}");
                let all_surfaces: Vec<String> = dict
                    .segment(&reading)
                    .iter()
                    .flat_map(|s| s.candidates.iter().map(|c| c.surface.clone()))
                    .collect();
                if !all_surfaces.contains(&expected) {
                    failures.push((reading, expected));
                }
            }
        };
        for &(stem_r, stem_s) in families {
            check(stem_r, stem_s, &mut failures);
        }
        for &(stem_r, stem_s) in secondary {
            check(stem_r, stem_s, &mut failures);
        }
        assert!(
            failures.is_empty(),
            "{} i-adjective conjugation(s) unreachable via segment():\n{}",
            failures.len(),
            failures
                .iter()
                .map(|(r, e)| format!("  {r:>12} → expected {e}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// Regression: `てき` had 的 Suffix (7408) dominant over 敵 Noun (5474),
    /// so `split_particle_head_segments` fired and shredded the reading
    /// into て+き — 敵 then vanished from every reachable parse because
    /// `てき+を+叩く` became `て+きを+叩く` after Noun+Particle merge.
    /// The runner-up gate keeps 2-char readings whole when they carry a
    /// strong Noun/Verb/Adj candidate (freq ≥ 4500) alongside the Suffix
    /// leader, so 敵 stays reachable in the てき segment.
    #[test]
    fn split_particle_head_keeps_content_runnerup() {
        let dict = Dictionary::new();
        // 敵 (Noun 5474) alongside 的 (Suffix 7408) → keep てき whole.
        let segs = dict.segment("てきをたたく");
        let readings: Vec<&str> = segs.iter().map(|s| s.reading.as_str()).collect();
        assert_eq!(
            readings,
            vec!["てき", "を", "たたく"],
            "てき must stay whole so 敵 is reachable, got {:?}",
            readings,
        );
        let teki_surfaces: Vec<&str> = segs[0]
            .candidates
            .iter()
            .map(|e| e.surface.as_str())
            .collect();
        assert!(
            teki_surfaces.contains(&"敵"),
            "敵 must appear in てき candidates, got {:?}",
            teki_surfaces,
        );
        // Sanity: がき's runner-up 餓鬼 (Noun 4353) sits BELOW the 4500
        // gate on purpose, so the がき split still fires for がき+的
        // reclass (previous behaviour preserved — not asserted per-parse
        // here since surrounding-context segmentation is orthogonal).
    }

    /// Regression: several stem-particle readings had niche 1-word dict
    /// entries (きょうは→教派, かれは→枯れ葉, そらに→空似, やまが→
    /// 山家, これが→...→之が) winning by 1-seg cost advantage over the
    /// everyday Noun+Particle split. The demotions in PRIORITY_OVERRIDES
    /// plus the reading-length gate in surface_adjustment restore the
    /// modern default. The dominant_pos tie-breaker keeps やま Noun 4500
    /// ahead of やま Suffix 4500 so Noun+Particle merge fires for やまは.
    #[test]
    fn stem_particle_defaults_to_noun_plus_particle() {
        use crate::engine::{ConversionEngine, SharedCore};
        let shared = SharedCore::new_hermetic();
        // Romaji key-streams are used directly so combined kana (きょ) don't
        // get mistyped as ki+yo → 器用 by a naive kana→key converter.
        let cases = [
            ("kyouha", "今日は"),
            ("kyouga", "今日が"),
            ("kareha", "彼は"),
            ("sorani", "空に"),
            ("sorade", "空で"),
            ("yamaga", "山が"),
            ("yamaha", "山は"),
            ("mizuwo", "水を"),
        ];
        for (input, want) in cases {
            let mut e = ConversionEngine::with_shared(shared.clone());
            for ch in input.chars() {
                e.process_key(ch);
            }
            let state = e.start_conversion().expect("start_conversion");
            let top: String = state
                .segments
                .iter()
                .filter_map(|s| s.candidates.first().map(String::as_str))
                .collect::<Vec<_>>()
                .join("");
            assert_eq!(top, want, "{input}: expected {want}, got {top}");
        }

        // Lone particles must still get their +0.2 surface==reading bonus
        // (the reading-length gate only fires at 3+ chars).
        for (input, want) in [("ha", "は"), ("no", "の"), ("kara", "から"), ("made", "まで")] {
            let mut e = ConversionEngine::with_shared(shared.clone());
            for ch in input.chars() {
                e.process_key(ch);
            }
            let state = e.start_conversion().expect("start_conversion");
            let top = state.segments[0].candidates[0].as_str();
            assert_eq!(top, want, "{input}: lone particle must top its candidate list");
        }
    }

    /// The Noun+Particle merge in merge_affix_compounds used to pull the
    /// homograph Noun / archaic-Particle candidates for common trailing
    /// particles into the compound Cartesian product — visible symptom:
    /// "後は" showing "後刃" / "跡刃" as sibling candidates, "後の"
    /// showing "後之" / "跡之". The role filter now restricts the right
    /// side to Particle POS with a top-1 cap, so only the modern default
    /// "は" / "の" propagates.
    #[test]
    fn noun_particle_merge_hides_homograph_kanji() {
        let dict = Dictionary::new();
        // Nonsense surfaces that must NOT appear in the compound candidates.
        let cases: &[(&str, &[&str])] = &[
            ("あとは", &["後刃", "跡刃", "蹟刃", "痕刃"]),
            ("あとの", &["後之", "跡之", "蹟之", "痕之"]),
            ("わたしは", &["私刃", "わたし刃", "渡し刃"]),
            ("わたしの", &["私之", "わたし之", "渡し之"]),
        ];
        for &(reading, forbidden) in cases {
            let segs = dict.segment(reading);
            let all_surfaces: Vec<&str> = segs
                .iter()
                .flat_map(|s| s.candidates.iter().map(|c| c.surface.as_str()))
                .collect();
            for bad in forbidden {
                assert!(
                    !all_surfaces.contains(bad),
                    "{reading}: nonsense surface {bad:?} leaked into candidates {all_surfaces:?}",
                );
            }
            // Sanity: the modern-particle form must still be present.
            let modern = match reading.chars().last().unwrap() {
                'は' => format!("{}は", &reading[..reading.len() - "は".len()]),
                'の' => format!("{}の", &reading[..reading.len() - "の".len()]),
                _ => unreachable!(),
            };
            // At least one surface should end with the modern particle
            // over a kanji stem (e.g. "後は" / "私の").
            let has_kanji_particle = all_surfaces.iter().any(|s| {
                s.ends_with(modern.chars().last().unwrap())
                    && s.chars().count() >= 2
                    && !s.starts_with(reading.chars().next().unwrap())
            });
            assert!(
                has_kanji_particle,
                "{reading}: expected at least one kanji-stem+particle candidate in {all_surfaces:?}",
            );
        }
    }

    /// Devin PR #3 #2 regression: row-level user-entry mutations must
    /// NOT wipe rows the other frontend added since our startup.
    ///
    /// The prior `sync_user_entries_to_store` path called
    /// `DELETE FROM user_entries` + `INSERT` from this process's stale
    /// in-memory snapshot. Two processes sharing the DB (IBus and
    /// Fcitx5 both installed) triggered irreversible data loss: any
    /// delete/edit/add via one frontend flushed the other frontend's
    /// concurrent additions.
    ///
    /// Simulate the scenario:
    /// 1. Dict A opens store, adds E1 via the persist path.
    /// 2. "Other frontend" writes E2 directly to the store (bypassing
    ///    Dict A's memory — i.e., Dict A doesn't know E2 exists).
    /// 3. Dict A deletes E1 via the persist path.
    /// 4. Dict B opens the same store fresh — E2 MUST survive.
    #[test]
    fn row_level_persist_preserves_concurrent_frontend_entries() {
        use crate::core::store::DictStore;
        let dir = unique_temp_dir("bonolith_test_row_level_persist");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dict.sqlite");

        let store = Arc::new(DictStore::open(&db_path).unwrap());

        // Dict A: our process. Add E1 via the persist path.
        let mut dict_a = Dictionary::new();
        dict_a.attach_store(store.clone());
        dict_a
            .add_user_entry_and_persist(DictionaryEntry {
                reading: "aaa".to_string(),
                surface: "AAA".to_string(),
                pos: PartOfSpeech::Noun,
                frequency: 8000,
            })
            .unwrap();

        // Other frontend: writes E2 directly to the DB. Dict A never
        // sees this — its in-memory snapshot only knows E1.
        store
            .upsert_user_entry(&DictionaryEntry {
                reading: "bbb".to_string(),
                surface: "BBB".to_string(),
                pos: PartOfSpeech::Noun,
                frequency: 8000,
            })
            .unwrap();

        // Dict A: remove E1 via the persist path. The prior bug
        // wrote Dict A's stale (only-E1) snapshot back and wiped E2.
        let removed = dict_a
            .remove_user_entry_and_persist("aaa", "AAA")
            .unwrap();
        assert!(removed);

        // Dict B: fresh process on the same store. E2 must still exist.
        let loaded = store.load_user_entries().unwrap();
        assert_eq!(loaded.len(), 1, "loaded rows: {:?}", loaded);
        assert_eq!(loaded[0].reading, "bbb");
        assert_eq!(loaded[0].surface, "BBB");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Same contract for `update_user_entry_and_persist`: editing a
    /// row in one frontend must not wipe rows the other frontend added.
    #[test]
    fn update_persist_preserves_concurrent_frontend_entries() {
        use crate::core::store::DictStore;
        let dir = unique_temp_dir("bonolith_test_update_persist");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dict.sqlite");

        let store = Arc::new(DictStore::open(&db_path).unwrap());

        let mut dict_a = Dictionary::new();
        dict_a.attach_store(store.clone());
        dict_a
            .add_user_entry_and_persist(DictionaryEntry {
                reading: "old".to_string(),
                surface: "OLD".to_string(),
                pos: PartOfSpeech::Noun,
                frequency: 8000,
            })
            .unwrap();

        // Other frontend adds a row Dict A doesn't know about.
        store
            .upsert_user_entry(&DictionaryEntry {
                reading: "keep".to_string(),
                surface: "KEEP".to_string(),
                pos: PartOfSpeech::Noun,
                frequency: 8000,
            })
            .unwrap();

        // Dict A edits its row.
        let updated = dict_a
            .update_user_entry_and_persist("old", "OLD", "new", "NEW")
            .unwrap();
        assert!(updated);

        // Both the renamed row AND the concurrently-added row survive.
        let loaded = store.load_user_entries().unwrap();
        let readings: Vec<&str> = loaded.iter().map(|e| e.reading.as_str()).collect();
        assert!(readings.contains(&"new"), "renamed row missing: {loaded:?}");
        assert!(readings.contains(&"keep"), "concurrent row wiped: {loaded:?}");
        assert!(!readings.contains(&"old"), "old row survived: {loaded:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (bug [6] in Fable-5 review 2026-08-31):
    /// re-registering an identical (reading, surface) via
    /// `add_user_entry_and_persist` must not create an in-memory
    /// duplicate row. SQLite dedupes via upsert; the prior code
    /// unconditionally appended to the memory Vec, so the dictionary
    /// manager listed the same word twice until daemon restart.
    #[test]
    fn re_add_same_user_entry_does_not_duplicate_in_memory() {
        let mut dict = Dictionary::new();
        let entry = DictionaryEntry {
            reading: "てすと".to_string(),
            surface: "テスト".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 8000,
        };
        dict.add_user_entry_and_persist(entry.clone()).unwrap();
        dict.add_user_entry_and_persist(entry.clone()).unwrap();

        let matches = dict
            .user_entries()
            .iter()
            .filter(|e| e.reading == "てすと" && e.surface == "テスト")
            .count();
        assert_eq!(
            matches, 1,
            "re-register must upsert in memory too, got {matches} copies of the same row",
        );
    }

    /// Regression (Devin PR #7 [D1] + [D7]): re-registering the same
    /// (reading, surface) with a DIFFERENT pos or frequency must
    /// bring memory in line with what SQLite upsert wrote, not keep
    /// the pre-existing stale row. Verifies memory and store agree
    /// after the second register, and that a fresh reload of the
    /// store returns the same metadata memory reports.
    #[test]
    fn re_add_user_entry_upserts_metadata_in_memory_and_store() {
        use crate::core::store::DictStore;
        let dir = unique_temp_dir("bonolith_test_re_add_upsert_metadata");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dict.sqlite");
        let store = Arc::new(DictStore::open(&db_path).unwrap());

        let mut dict = Dictionary::new();
        dict.attach_store(store.clone());
        dict.add_user_entry_and_persist(DictionaryEntry {
            reading: "zzz-reading".to_string(),
            surface: "ZZZ".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 3000,
        })
        .unwrap();
        // Re-register with a different pos AND frequency.
        dict.add_user_entry_and_persist(DictionaryEntry {
            reading: "zzz-reading".to_string(),
            surface: "ZZZ".to_string(),
            pos: PartOfSpeech::Verb,
            frequency: 9500,
        })
        .unwrap();

        let mem_matches: Vec<&DictionaryEntry> = dict
            .user_entries()
            .iter()
            .filter(|e| e.reading == "zzz-reading" && e.surface == "ZZZ")
            .collect();
        assert_eq!(mem_matches.len(), 1, "memory must dedupe re-register");
        assert_eq!(mem_matches[0].pos, PartOfSpeech::Verb);
        assert_eq!(mem_matches[0].frequency, 9500);

        // Fresh reload from SQLite must return the new metadata too.
        let loaded = store.load_user_entries().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].reading, "zzz-reading");
        assert_eq!(loaded[0].surface, "ZZZ");
        assert_eq!(loaded[0].pos, PartOfSpeech::Verb);
        assert_eq!(loaded[0].frequency, 9500);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (Devin PR #7 [D2] + [D7]): editing a row so its
    /// new identity collides with a pre-existing row must adopt the
    /// new_entry's pos and frequency (matching what SQLite's UPSERT
    /// writes), not silently keep the pre-existing row's stale
    /// metadata. Verifies memory-vs-store parity across the edit.
    #[test]
    fn update_user_entry_to_collision_adopts_new_metadata() {
        use crate::core::store::DictStore;
        let dir = unique_temp_dir("bonolith_test_update_collision_adopts");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("dict.sqlite");
        let store = Arc::new(DictStore::open(&db_path).unwrap());

        let mut dict = Dictionary::new();
        dict.attach_store(store.clone());
        // Row A (Noun, freq 4000) will be renamed onto row B's identity.
        dict.add_user_entry_and_persist(DictionaryEntry {
            reading: "aa-reading".to_string(),
            surface: "AA".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 4000,
        })
        .unwrap();
        // Row B (Verb, freq 5000) — will be collided into by the edit.
        dict.add_user_entry_and_persist(DictionaryEntry {
            reading: "bb-reading".to_string(),
            surface: "BB".to_string(),
            pos: PartOfSpeech::Verb,
            frequency: 5000,
        })
        .unwrap();

        // Rename row A onto (bb-reading, BB). update_user_entry_by_identity
        // carries A's pos/freq into new_entry.
        let updated = dict
            .update_user_entry_and_persist("aa-reading", "AA", "bb-reading", "BB")
            .unwrap();
        assert!(updated);

        let mem_matches: Vec<&DictionaryEntry> = dict
            .user_entries()
            .iter()
            .filter(|e| e.reading == "bb-reading" && e.surface == "BB")
            .collect();
        assert_eq!(mem_matches.len(), 1, "collision must not duplicate memory");
        // new_entry's metadata (from row A: Noun / 4000) wins in both
        // memory and store — that's the SQLite upsert semantics.
        assert_eq!(mem_matches[0].pos, PartOfSpeech::Noun);
        assert_eq!(mem_matches[0].frequency, 4000);

        let loaded = store.load_user_entries().unwrap();
        let bb: Vec<&DictionaryEntry> = loaded
            .iter()
            .filter(|e| e.reading == "bb-reading" && e.surface == "BB")
            .collect();
        assert_eq!(bb.len(), 1);
        assert_eq!(bb[0].pos, PartOfSpeech::Noun);
        assert_eq!(bb[0].frequency, 4000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (bug [6] continued): editing a row so its new
    /// identity collides with a pre-existing row must not leave two
    /// memory copies of the new identity. `replace_user_entries`
    /// filters the old row out, then the new row is appended only if
    /// nothing else already carries the same identity.
    #[test]
    fn edit_to_existing_identity_does_not_duplicate_in_memory() {
        let mut dict = Dictionary::new();
        dict.add_user_entry_and_persist(DictionaryEntry {
            reading: "あ".to_string(),
            surface: "A".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 8000,
        })
        .unwrap();
        dict.add_user_entry_and_persist(DictionaryEntry {
            reading: "い".to_string(),
            surface: "I".to_string(),
            pos: PartOfSpeech::Noun,
            frequency: 8000,
        })
        .unwrap();

        // Rename "あ→A" onto the pre-existing (い, I) identity.
        let updated = dict
            .update_user_entry_and_persist("あ", "A", "い", "I")
            .unwrap();
        assert!(updated);

        let matches = dict
            .user_entries()
            .iter()
            .filter(|e| e.reading == "い" && e.surface == "I")
            .count();
        assert_eq!(
            matches, 1,
            "edit onto an existing identity must not create a memory duplicate",
        );
    }
}

