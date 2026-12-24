//! Built-in ExEdit effect definitions used to read a project file.
//!
//! A `.aup` project stores each effect as a block of numeric trackbar and checkbox
//! values plus a length of extended data; the names those values answer to live only in
//! ExEdit itself. This table re-keys the binary slots to the object-file names the
//! importer already understands, in the order ExEdit registers its built-in effects.
//!
//! Parameters come from ExEdit 0.92's effect table as mirrored by AupDotNet
//! (<https://github.com/karoterra/AupDotNet>), whose per-effect definitions match the
//! binary layout this module reads. Each checkbox records whether it stores a value:
//! `参照ファイル`, `色の設定` and similar entries are dialog buttons that own a slot but
//! never carry a value, so writing one would invent a parameter the object never had.
//! Effects later than that table, and effects added by third-party filters, keep their
//! display name only and import as placeholders.

/// One built-in effect slot: its canonical name, trackbar names with their scales,
/// and checkbox names, all in ExEdit's registration order.
pub(super) struct EffectDefinition {
    pub name: &'static str,
    /// `(name, scale)`: a stored integer divides by `scale` to reach the displayed value.
    pub trackbars: &'static [(&'static str, i32)],
    /// `(name, stores a value)`: a button owns a slot but never carries one.
    pub checkboxes: &'static [(&'static str, bool)],
}

/// Indexed by the effect slot ExEdit numbered in the project file.
pub(super) static EFFECT_DEFINITIONS: &[Option<EffectDefinition>] = &[
    // 0
    Some(EffectDefinition {
        name: "動画ファイル",
        trackbars: &[("再生位置", 1), ("再生速度", 10)],
        checkboxes: &[
            ("ループ再生", true),
            ("アルファチャンネルを読み込む", true),
            ("参照ファイル", false),
        ],
    }),
    // 1
    Some(EffectDefinition {
        name: "画像ファイル",
        trackbars: &[],
        checkboxes: &[("参照ファイル", false)],
    }),
    // 2
    Some(EffectDefinition {
        name: "音声ファイル",
        trackbars: &[("再生位置", 100), ("再生速度", 10)],
        checkboxes: &[
            ("ループ再生", true),
            ("動画ファイルと連携", true),
            ("参照ファイル", false),
        ],
    }),
    // 3
    Some(EffectDefinition {
        name: "テキスト",
        trackbars: &[("サイズ", 1), ("表示速度", 10)],
        checkboxes: &[
            ("文字毎に個別オブジェクト", true),
            ("移動座標上に表示する", true),
            ("自動スクロール", true),
            ("B", true),
            ("I", true),
        ],
    }),
    // 4
    Some(EffectDefinition {
        name: "図形",
        trackbars: &[("サイズ", 1), ("縦横比", 10), ("ライン幅", 1)],
        checkboxes: &[("背景", false), ("色の設定", false)],
    }),
    // 5
    Some(EffectDefinition {
        name: "フレームバッファ",
        trackbars: &[],
        checkboxes: &[("フレームバッファをクリア", true)],
    }),
    // 6
    Some(EffectDefinition {
        name: "音声波形表示",
        trackbars: &[("横幅", 1), ("高さ", 1), ("音量", 10), ("再生位置", 100)],
        checkboxes: &[
            ("Type1", false),
            ("波形の色", false),
            ("参照ファイル", false),
            ("編集全体の音声を元にする", true),
            ("設定", false),
        ],
    }),
    // 7
    Some(EffectDefinition {
        name: "シーン",
        trackbars: &[("再生位置", 1), ("再生速度", 10)],
        checkboxes: &[("ループ再生", true), ("シーン選択", false)],
    }),
    // 8
    Some(EffectDefinition {
        name: "シーン(音声)",
        trackbars: &[("再生位置", 1), ("再生速度", 10)],
        checkboxes: &[
            ("ループ再生", true),
            ("シーンと連携", true),
            ("シーン選択", false),
        ],
    }),
    // 9
    Some(EffectDefinition {
        name: "直前オブジェクト",
        trackbars: &[],
        checkboxes: &[],
    }),
    // 10
    Some(EffectDefinition {
        name: "標準描画",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("Z", 10),
            ("拡大率", 100),
            ("透明度", 10),
            ("回転", 100),
        ],
        checkboxes: &[("通常", false)],
    }),
    // 11
    Some(EffectDefinition {
        name: "拡張描画",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("Z", 10),
            ("拡大率", 100),
            ("透明度", 10),
            ("縦横比", 10),
            ("X軸回転", 100),
            ("Y軸回転", 100),
            ("Z軸回転", 100),
            ("中心X", 10),
            ("中心Y", 10),
            ("中心Z", 10),
        ],
        checkboxes: &[("通常", false), ("裏面を表示しない", true)],
    }),
    // 12
    Some(EffectDefinition {
        name: "標準再生",
        trackbars: &[("音量", 10), ("左右", 10)],
        checkboxes: &[],
    }),
    // 13
    Some(EffectDefinition {
        name: "パーティクル出力",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("Z", 10),
            ("出力頻度", 10),
            ("出力速度", 10),
            ("加速度", 10),
            ("出力方向", 10),
            ("拡散角度", 10),
            ("透過率", 10),
            ("透過速度", 10),
            ("拡大率", 100),
            ("拡大速度", 100),
            ("回転角", 100),
            ("回転速度", 100),
            ("重力", 10),
            ("生存時間", 10),
        ],
        checkboxes: &[
            ("出力方向の基準を移動方向にする", true),
            ("移動範囲の座標からランダムに出力", true),
            ("3Dランダム回転", true),
            ("通常", false),
            ("終了点で全て消えるように調節する", true),
        ],
    }),
    // 14
    Some(EffectDefinition {
        name: "シーンチェンジ",
        trackbars: &[("調整", 100), ("track1", 100)],
        checkboxes: &[("反転", true), ("check0", true), ("クロスフェード", false)],
    }),
    // 15
    Some(EffectDefinition {
        name: "色調補正",
        trackbars: &[
            ("明るさ", 10),
            ("ｺﾝﾄﾗｽﾄ", 10),
            ("色相", 10),
            ("輝度", 10),
            ("彩度", 10),
        ],
        checkboxes: &[("飽和する", true)],
    }),
    // 16
    Some(EffectDefinition {
        name: "色調補正",
        trackbars: &[
            ("明るさ", 10),
            ("ｺﾝﾄﾗｽﾄ", 10),
            ("色相", 10),
            ("輝度", 10),
            ("彩度", 10),
        ],
        checkboxes: &[("飽和する", true)],
    }),
    // 17
    Some(EffectDefinition {
        name: "クリッピング",
        trackbars: &[("上", 1), ("下", 1), ("左", 1), ("右", 1)],
        checkboxes: &[("中心の位置を変更", true)],
    }),
    // 18
    Some(EffectDefinition {
        name: "ぼかし",
        trackbars: &[("範囲", 1), ("縦横比", 10), ("光の強さ", 1)],
        checkboxes: &[("サイズ固定", true)],
    }),
    // 19
    Some(EffectDefinition {
        name: "境界ぼかし",
        trackbars: &[("範囲", 1), ("縦横比", 10)],
        checkboxes: &[("透明度の境界をぼかす", true)],
    }),
    // 20
    Some(EffectDefinition {
        name: "ぼかし",
        trackbars: &[("範囲", 1), ("縦横比", 10), ("光の強さ", 1)],
        checkboxes: &[],
    }),
    // 21
    Some(EffectDefinition {
        name: "モザイク",
        trackbars: &[("サイズ", 1)],
        checkboxes: &[("タイル風", true)],
    }),
    // 22
    Some(EffectDefinition {
        name: "モザイク",
        trackbars: &[("サイズ", 1)],
        checkboxes: &[("タイル風", true)],
    }),
    // 23
    Some(EffectDefinition {
        name: "発光",
        trackbars: &[("強さ", 10), ("拡散", 1), ("しきい値", 10), ("拡散速度", 1)],
        checkboxes: &[("光色の設定", false), ("サイズ固定", true)],
    }),
    // 24
    Some(EffectDefinition {
        name: "発光",
        trackbars: &[("強さ", 10), ("拡散", 1), ("しきい値", 10), ("拡散速度", 1)],
        checkboxes: &[("光色の設定", false)],
    }),
    // 25
    Some(EffectDefinition {
        name: "閃光",
        trackbars: &[("強さ", 10), ("X", 1), ("Y", 1)],
        checkboxes: &[
            ("前方に合成", false),
            ("光色の設定", false),
            ("サイズ固定", true),
        ],
    }),
    // 26
    Some(EffectDefinition {
        name: "拡散光",
        trackbars: &[("強さ", 10), ("拡散", 1)],
        checkboxes: &[("サイズ固定", true)],
    }),
    // 27
    Some(EffectDefinition {
        name: "拡散光",
        trackbars: &[("強さ", 10), ("拡散", 1)],
        checkboxes: &[],
    }),
    // 28
    Some(EffectDefinition {
        name: "グロー",
        trackbars: &[("強さ", 10), ("拡散", 1), ("しきい値", 10), ("ぼかし", 1)],
        checkboxes: &[("通常", false), ("光色の設定", false), ("光成分のみ", true)],
    }),
    // 29
    Some(EffectDefinition {
        name: "グロー",
        trackbars: &[("強さ", 10), ("拡散", 1), ("しきい値", 10), ("ぼかし", 1)],
        checkboxes: &[("通常", false), ("光色の設定", false)],
    }),
    // 30
    Some(EffectDefinition {
        name: "クロマキー",
        trackbars: &[("色相範囲", 1), ("彩度範囲", 1), ("境界補正", 1)],
        checkboxes: &[
            ("色彩補正", true),
            ("透過補正", true),
            ("キー色の取得", false),
        ],
    }),
    // 31
    Some(EffectDefinition {
        name: "カラーキー",
        trackbars: &[("輝度範囲", 1), ("色差範囲", 1), ("境界補正", 1)],
        checkboxes: &[("キー色の取得", false)],
    }),
    // 32
    Some(EffectDefinition {
        name: "ルミナンスキー",
        trackbars: &[("基準輝度", 1), ("ぼかし", 1)],
        checkboxes: &[("暗い部分を透過", false)],
    }),
    // 33
    Some(EffectDefinition {
        name: "ライト",
        trackbars: &[("強さ", 10), ("拡散", 1), ("比率", 10)],
        checkboxes: &[("逆光", true), ("色の設定", false)],
    }),
    // 34
    Some(EffectDefinition {
        name: "シャドー",
        trackbars: &[("X", 1), ("Y", 1), ("濃さ", 10), ("拡散", 1)],
        checkboxes: &[
            ("影を別オブジェクトで描画", true),
            ("影色の設定", false),
            ("パターン画像ファイル", false),
        ],
    }),
    // 35
    Some(EffectDefinition {
        name: "縁取り",
        trackbars: &[("サイズ", 1), ("ぼかし", 1)],
        checkboxes: &[("縁色の設定", false), ("パターン画像ファイル", false)],
    }),
    // 36
    Some(EffectDefinition {
        name: "凸エッジ",
        trackbars: &[("幅", 1), ("高さ", 100), ("角度", 10)],
        checkboxes: &[],
    }),
    // 37
    Some(EffectDefinition {
        name: "エッジ抽出",
        trackbars: &[("強さ", 10), ("しきい値", 100)],
        checkboxes: &[
            ("輝度エッジを抽出", true),
            ("透明度エッジを抽出", true),
            ("色の設定", false),
        ],
    }),
    // 38
    Some(EffectDefinition {
        name: "シャープ",
        trackbars: &[("強さ", 10), ("範囲", 1)],
        checkboxes: &[],
    }),
    // 39
    Some(EffectDefinition {
        name: "フェード",
        trackbars: &[("イン", 100), ("アウト", 100)],
        checkboxes: &[],
    }),
    // 40
    Some(EffectDefinition {
        name: "ワイプ",
        trackbars: &[("イン", 100), ("アウト", 100), ("ぼかし", 1)],
        checkboxes: &[
            ("反転(イン)", true),
            ("反転(アウト)", true),
            ("ワイプ(円)", false),
        ],
    }),
    // 41
    Some(EffectDefinition {
        name: "マスク",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("回転", 100),
            ("サイズ", 1),
            ("縦横比", 10),
            ("ぼかし", 1),
        ],
        checkboxes: &[
            ("背景", false),
            ("マスクの反転", true),
            ("元のサイズに合わせる", true),
        ],
    }),
    // 42
    Some(EffectDefinition {
        name: "斜めクリッピング",
        trackbars: &[
            ("中心X", 1),
            ("中心Y", 1),
            ("角度", 10),
            ("ぼかし", 1),
            ("幅", 1),
        ],
        checkboxes: &[],
    }),
    // 43
    Some(EffectDefinition {
        name: "放射ブラー",
        trackbars: &[("範囲", 10), ("X", 1), ("Y", 1)],
        checkboxes: &[("サイズ固定", true)],
    }),
    // 44
    Some(EffectDefinition {
        name: "放射ブラー",
        trackbars: &[("範囲", 10), ("X", 1), ("Y", 1)],
        checkboxes: &[],
    }),
    // 45
    Some(EffectDefinition {
        name: "方向ブラー",
        trackbars: &[("範囲", 1), ("角度", 10)],
        checkboxes: &[("サイズ固定", true)],
    }),
    // 46
    Some(EffectDefinition {
        name: "方向ブラー",
        trackbars: &[("範囲", 1), ("角度", 10)],
        checkboxes: &[],
    }),
    // 47
    Some(EffectDefinition {
        name: "レンズブラー",
        trackbars: &[("範囲", 1), ("光の強さ", 1)],
        checkboxes: &[("サイズ固定", true)],
    }),
    // 48
    Some(EffectDefinition {
        name: "レンズブラー",
        trackbars: &[("範囲", 1), ("光の強さ", 1)],
        checkboxes: &[],
    }),
    // 49
    Some(EffectDefinition {
        name: "モーションブラー",
        trackbars: &[("間隔", 1), ("分解能", 1)],
        checkboxes: &[
            ("残像", true),
            ("オフスクリーン描画", true),
            ("出力時に分解能を上げる", true),
        ],
    }),
    // 50
    Some(EffectDefinition {
        name: "モーションブラー",
        trackbars: &[("間隔", 1), ("分解能", 1)],
        checkboxes: &[("出力時に分解能を上げる", true)],
    }),
    // 51
    Some(EffectDefinition {
        name: "座標",
        trackbars: &[("X", 10), ("Y", 10), ("Z", 10)],
        checkboxes: &[],
    }),
    // 52
    Some(EffectDefinition {
        name: "拡大率",
        trackbars: &[("拡大率", 100), ("X", 100), ("Y", 100)],
        checkboxes: &[],
    }),
    // 53
    Some(EffectDefinition {
        name: "透明度",
        trackbars: &[("透明度", 10)],
        checkboxes: &[],
    }),
    // 54
    Some(EffectDefinition {
        name: "回転",
        trackbars: &[("X", 100), ("Y", 100), ("Z", 100)],
        checkboxes: &[],
    }),
    // 55
    Some(EffectDefinition {
        name: "領域拡張",
        trackbars: &[("上", 1), ("下", 1), ("左", 1), ("右", 1)],
        checkboxes: &[("塗りつぶし", true)],
    }),
    // 56
    Some(EffectDefinition {
        name: "リサイズ",
        trackbars: &[("拡大率", 100), ("X", 100), ("Y", 100)],
        checkboxes: &[("補間なし", true), ("ドット数でサイズ指定", true)],
    }),
    // 57
    Some(EffectDefinition {
        name: "ローテーション",
        trackbars: &[("90度回転", 1)],
        checkboxes: &[],
    }),
    // 58
    Some(EffectDefinition {
        name: "振動",
        trackbars: &[("X", 1), ("Y", 1), ("Z", 1), ("周期", 1)],
        checkboxes: &[("ランダムに強さを変える", true), ("複雑に振動", true)],
    }),
    // 59
    Some(EffectDefinition {
        name: "振動",
        trackbars: &[("X", 1), ("Y", 1), ("Z", 1), ("周期", 1)],
        checkboxes: &[("ランダムに強さを変える", true), ("複雑に振動", true)],
    }),
    // 60
    Some(EffectDefinition {
        name: "反転",
        trackbars: &[],
        checkboxes: &[
            ("上下反転", true),
            ("左右反転", true),
            ("輝度反転", true),
            ("色相反転", true),
            ("透明度反転", true),
        ],
    }),
    // 61
    Some(EffectDefinition {
        name: "反転",
        trackbars: &[],
        checkboxes: &[
            ("上下反転", true),
            ("左右反転", true),
            ("輝度反転", true),
            ("色相反転", true),
        ],
    }),
    // 62
    Some(EffectDefinition {
        name: "ミラー",
        trackbars: &[("透明度", 10), ("減衰", 10), ("境目調整", 1)],
        checkboxes: &[("上側", false), ("中心の位置を変更", true)],
    }),
    // 63
    Some(EffectDefinition {
        name: "ラスター",
        trackbars: &[("横幅", 1), ("高さ", 1), ("周期", 100)],
        checkboxes: &[("縦ラスター", true), ("ランダム振幅", true)],
    }),
    // 64
    Some(EffectDefinition {
        name: "ラスター",
        trackbars: &[("横幅", 1), ("高さ", 1), ("周期", 100)],
        checkboxes: &[("縦ラスター", true), ("ランダム振幅", true)],
    }),
    // 65
    Some(EffectDefinition {
        name: "波紋",
        trackbars: &[
            ("中心X", 1),
            ("中心Y", 1),
            ("幅", 10),
            ("高さ", 10),
            ("速度", 10),
        ],
        checkboxes: &[("詳細設定", false)],
    }),
    // 66
    Some(EffectDefinition {
        name: "画像ループ",
        trackbars: &[("横回数", 1), ("縦回数", 1), ("速度X", 10), ("速度Y", 10)],
        checkboxes: &[("個別オブジェクト", true)],
    }),
    // 67
    Some(EffectDefinition {
        name: "画像ループ",
        trackbars: &[("横回数", 1), ("縦回数", 1), ("速度X", 10), ("速度Y", 10)],
        checkboxes: &[],
    }),
    // 68
    Some(EffectDefinition {
        name: "極座標変換",
        trackbars: &[("中心幅", 1), ("拡大率", 10), ("回転", 10), ("渦巻", 100)],
        checkboxes: &[],
    }),
    // 69
    Some(EffectDefinition {
        name: "ディスプレイスメントマップ",
        trackbars: &[
            ("param0", 10),
            ("param1", 10),
            ("X", 10),
            ("Y", 10),
            ("回転", 100),
            ("サイズ", 1),
            ("縦横比", 10),
            ("ぼかし", 1),
        ],
        checkboxes: &[
            ("背景", false),
            ("移動変形", false),
            ("元のサイズに合わせる", true),
        ],
    }),
    // 70
    Some(EffectDefinition {
        name: "ノイズ",
        trackbars: &[
            ("強さ", 10),
            ("速度X", 10),
            ("速度Y", 10),
            ("変化速度", 10),
            ("周期X", 100),
            ("周期Y", 100),
            ("しきい値", 10),
        ],
        checkboxes: &[
            ("アルファ値と乗算", false),
            ("Type1", false),
            ("設定", false),
        ],
    }),
    // 71
    Some(EffectDefinition {
        name: "色ずれ",
        trackbars: &[("ずれ幅", 1), ("角度", 10), ("強さ", 1)],
        checkboxes: &[("赤緑A", false)],
    }),
    // 72
    Some(EffectDefinition {
        name: "色ずれ",
        trackbars: &[("ずれ幅", 1), ("角度", 10), ("強さ", 1)],
        checkboxes: &[("赤緑", false)],
    }),
    // 73
    Some(EffectDefinition {
        name: "単色化",
        trackbars: &[("強さ", 10)],
        checkboxes: &[("色の設定", false), ("輝度を保持する", true)],
    }),
    // 74
    Some(EffectDefinition {
        name: "単色化",
        trackbars: &[("強さ", 10)],
        checkboxes: &[("色の設定", false), ("輝度を保持する", true)],
    }),
    // 75
    Some(EffectDefinition {
        name: "グラデーション",
        trackbars: &[
            ("強さ", 10),
            ("中心X", 1),
            ("中心Y", 1),
            ("角度", 10),
            ("幅", 1),
        ],
        checkboxes: &[
            ("通常", false),
            ("線", false),
            ("開始色", false),
            ("終了色", false),
        ],
    }),
    // 76
    Some(EffectDefinition {
        name: "拡張色設定",
        trackbars: &[("R", 0), ("G", 0), ("B", 0)],
        checkboxes: &[("RGB⇔HSV", true), ("開始色", false), ("終了色", false)],
    }),
    // 77
    Some(EffectDefinition {
        name: "拡張色設定",
        trackbars: &[("R", 0), ("G", 0), ("B", 0)],
        checkboxes: &[("RGB⇔HSV", true), ("開始色", false), ("終了色", false)],
    }),
    // 78
    Some(EffectDefinition {
        name: "特定色域変換",
        trackbars: &[("色相範囲", 1), ("彩度範囲", 1), ("境界補正", 1)],
        checkboxes: &[("変換前の色の取得", false), ("変換後の色の取得", false)],
    }),
    // 79
    Some(EffectDefinition {
        name: "アニメーション効果",
        trackbars: &[
            ("track0", 100),
            ("track1", 100),
            ("track2", 100),
            ("track3", 100),
        ],
        checkboxes: &[("震える", false), ("check0", true)],
    }),
    // 80
    Some(EffectDefinition {
        name: "カスタムオブジェクト",
        trackbars: &[
            ("track0", 100),
            ("track1", 100),
            ("track2", 100),
            ("track3", 100),
        ],
        checkboxes: &[("集中線", false), ("check0", true)],
    }),
    // 81
    Some(EffectDefinition {
        name: "スクリプト制御",
        trackbars: &[],
        checkboxes: &[],
    }),
    // 82
    Some(EffectDefinition {
        name: "動画ファイル合成",
        trackbars: &[
            ("再生位置", 1),
            ("再生速度", 10),
            ("X", 1),
            ("Y", 1),
            ("拡大率", 10),
        ],
        checkboxes: &[
            ("ループ再生", true),
            ("動画ファイルの同期", true),
            ("ループ画像", true),
            ("参照ファイル", false),
            ("色情報を上書き", false),
        ],
    }),
    // 83
    Some(EffectDefinition {
        name: "画像ファイル合成",
        trackbars: &[("X", 1), ("Y", 1), ("拡大率", 10)],
        checkboxes: &[
            ("ループ画像", true),
            ("参照ファイル", false),
            ("前方から合成", false),
        ],
    }),
    // 84
    Some(EffectDefinition {
        name: "インターレース解除",
        trackbars: &[],
        checkboxes: &[("奇数解除", false)],
    }),
    // 85
    Some(EffectDefinition {
        name: "カメラ制御オプション",
        trackbars: &[],
        checkboxes: &[
            ("カメラの方を向く", true),
            ("カメラの方を向く(縦横方向のみ)", true),
            ("カメラの方を向く(横方向のみ)", true),
            ("シャドーの対象から外す", true),
        ],
    }),
    // 86
    Some(EffectDefinition {
        name: "オフスクリーン描画",
        trackbars: &[],
        checkboxes: &[],
    }),
    // 87
    Some(EffectDefinition {
        name: "オブジェクト分割",
        trackbars: &[("横分割数", 1), ("縦分割数", 1)],
        checkboxes: &[],
    }),
    // 88
    Some(EffectDefinition {
        name: "部分フィルタ",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("回転", 100),
            ("サイズ", 1),
            ("縦横比", 10),
            ("ぼかし", 1),
        ],
        checkboxes: &[("背景", false), ("マスクの反転", true)],
    }),
    // 89
    Some(EffectDefinition {
        name: "音量フェード",
        trackbars: &[("イン", 100), ("アウト", 100)],
        checkboxes: &[],
    }),
    // 90
    Some(EffectDefinition {
        name: "音声ディレイ",
        trackbars: &[("強さ", 10), ("遅延(ms)", 1)],
        checkboxes: &[],
    }),
    // 91
    Some(EffectDefinition {
        name: "音声ディレイ",
        trackbars: &[("強さ", 10), ("遅延(ms)", 1)],
        checkboxes: &[],
    }),
    // 92
    Some(EffectDefinition {
        name: "モノラル化",
        trackbars: &[("比率", 1)],
        checkboxes: &[],
    }),
    // 93
    Some(EffectDefinition {
        name: "時間制御",
        trackbars: &[("位置", 100), ("繰り返し", 1), ("コマ落ち", 1)],
        checkboxes: &[("フレーム番号指定", true)],
    }),
    // 94
    Some(EffectDefinition {
        name: "グループ制御",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("Z", 10),
            ("拡大率", 100),
            ("X軸回転", 100),
            ("Y軸回転", 100),
            ("Z軸回転", 100),
        ],
        checkboxes: &[
            ("上位グループ制御の影響を受ける", true),
            ("同じグループのオブジェクトを対象にする", true),
        ],
    }),
    // 95
    Some(EffectDefinition {
        name: "カメラ制御",
        trackbars: &[
            ("X", 10),
            ("Y", 10),
            ("Z", 10),
            ("目標X", 10),
            ("目標Y", 10),
            ("目標Z", 10),
            ("目標ﾚｲﾔ", 1),
            ("傾き", 100),
            ("深度ぼけ", 10),
            ("視野角", 100),
        ],
        checkboxes: &[("Zバッファ/シャドウマップを有効にする", true)],
    }),
    None,
    // 97
    Some(EffectDefinition {
        name: "カメラ効果",
        trackbars: &[
            ("track0", 100),
            ("track1", 100),
            ("track2", 100),
            ("track3", 100),
        ],
        checkboxes: &[("手ぶれ", false), ("check0", true)],
    }),
    // 98
    Some(EffectDefinition {
        name: "シャドー(カメラ制御)",
        trackbars: &[
            ("光源X", 10),
            ("光源Y", 10),
            ("光源Z", 10),
            ("濃さ", 10),
            ("精度", 1),
        ],
        checkboxes: &[],
    }),
    // 99
    Some(EffectDefinition {
        name: "スクリプト(カメラ制御)",
        trackbars: &[],
        checkboxes: &[],
    }),
    // 100
    Some(EffectDefinition {
        name: "ノイズ除去フィルタ",
        trackbars: &[("強さ", 1), ("範囲", 1), ("しきい値", 1)],
        checkboxes: &[],
    }),
    // 101
    Some(EffectDefinition {
        name: "シャープフィルタ",
        trackbars: &[("強さ", 1), ("範囲", 1), ("下限値", 1), ("上限値", 1)],
        checkboxes: &[],
    }),
    // 102
    Some(EffectDefinition {
        name: "ぼかしフィルタ",
        trackbars: &[("強さ", 1), ("範囲", 1), ("下限値", 1), ("上限値", 1)],
        checkboxes: &[],
    }),
    // 103
    Some(EffectDefinition {
        name: "クリッピング＆リサイズ",
        trackbars: &[("上", 1), ("下", 1), ("左", 1), ("右", 1)],
        checkboxes: &[],
    }),
    // 104
    Some(EffectDefinition {
        name: "縁塗りつぶし",
        trackbars: &[("上", 1), ("下", 1), ("左", 1), ("右", 1)],
        checkboxes: &[("中央に配置", true), ("縁の色で塗る", true)],
    }),
    // 105
    Some(EffectDefinition {
        name: "色調補正",
        trackbars: &[
            ("明るさ", 1),
            ("コントラスト", 1),
            ("ガンマ", 1),
            ("輝度", 1),
            ("色の濃さ", 1),
            ("色合い", 1),
        ],
        checkboxes: &[],
    }),
    // 106
    Some(EffectDefinition {
        name: "拡張色調補正",
        trackbars: &[
            ("Y(offs)", 1),
            ("Y(gain)", 1),
            ("Cb(offs)", 1),
            ("Cb(gain)", 1),
            ("Cr(offs)", 1),
            ("Cr(gain)", 1),
            ("R(offs)", 1),
            ("R(gain)", 1),
            ("R(gamm)", 1),
            ("G(offs)", 1),
            ("G(gain)", 1),
            ("G(gamm)", 1),
            ("B(offs)", 1),
            ("B(gain)", 1),
            ("B(gamm)", 1),
        ],
        checkboxes: &[
            ("RGBの同期", true),
            ("TV -> PC スケール補正", true),
            ("PC -> TV スケール補正", true),
        ],
    }),
    // 107
    Some(EffectDefinition {
        name: "音量の調整",
        trackbars: &[("レベル", 1)],
        checkboxes: &[],
    }),
];
