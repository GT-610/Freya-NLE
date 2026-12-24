<p align="center">
  <img src="../../assets/splash.svg" width="256">
</p>

<p align="center"><b>AviUtlの編集感覚をRust・Slint・wgpuで作り直した動画編集ソフト</b></p>

<p align="center">
  <a href="https://github.com/GT-610/freya-nle">GitHub</a>
  / <a href="https://github.com/GT-610/freya-nle/releases">リリース</a>
</p>

<p align="center">
  <a href="../../README.md">English</a> / <b>日本語</b> / <a href="./README.zh_CN.md">简体中文</a>
</p>

> Freya NLE は引き続き [`LICENSE`](../../LICENSE) の GNU AGPL v3 の下で公開されています。Freya NLE は、一般ユーザーの LLM 事前学習研究を禁止する一方で自社の内部研究モデルを制限しないという Anthropic PBC の 2026 年 12 月 18 日の方針を明確に拒否します。当プロジェクトは、Anthropic が Freya NLE のオリジナル貢献をクローリング、取り込み、モデルの学習、ファインチューニング、蒸留、評価に利用することを歓迎せず、支持しません。Anthropic がこの二重基準を撤回し、これらの目的に当プロジェクトのオリジナル貢献を使用しないよう強く求めます。詳しくは [`NO_ANTHROPIC.md`](../../NO_ANTHROPIC.md) をご覧ください。

> [!NOTE]
> Freya NLEは0.8までAviQtl-Plusという名前でした。古いリンクはリダイレクトされ、`.aviqtl`プロジェクトと`.aviqtlfrag`フラグメントは引き続き開けます。各識別子の変更はCHANGELOGに記録しています。

> [!IMPORTANT]
> Freya NLEは[TeamNeoUtl/NeoUtl](https://codeberg.org/TeamNeoUtl/NeoUtl)のforkであり、上流のNeoUtlは**Rust + egui + wgpu**で作り直されましたが、Freya NLEは**Qt Quick + QRhi + ECS**の路線を続け、その後フロントエンドを**Slint**へ移しました。0.8でQtフロントエンドを廃止し、**現在のビルドはRust + Slint + wgpuのみ**です。詳しい経緯は[プロジェクトについて](https://aviqtl.gt610.dpdns.org/guide/start-here/about)をご覧ください。

## [Freya NLE](https://github.com/GT-610/freya-nle)とは

<img src="../../assets/screenshot.webp" alt="プレビュー、タイムライン、メディアライブラリを表示したFreya NLEの統合ワークスペース">

**AviUtl 1.10** & **ExEdit 0.92**の操作感を踏襲しつつ、**AviUtlを超える性能**を持つ動画編集ソフトを開発するプロジェクトです。

開発を導く編集モデルの互換目標については、[AviUtl操作感の目標](https://aviqtl.gt610.dpdns.org/developer/operability-targets)をご覧ください。

### 主な特徴

- AviUtlに酷似したUI
- **フラグメント（.freyafrag）**はクリップのまとまりを劣化なく保存し、別の場所に挿入できます。`.aviqtlfrag`も開けます
- **AviUtl拡張編集のオブジェクトファイル（.exo）とプロジェクトファイル（.aup / AviUtl2 .aup2）**の読み込み
- **拡張編集スクリプトが動作**：カスタムオブジェクトやアニメーション効果のLuaをサンドボックスで実行し、ピクセル、音声、ローカル動画にアクセスできます
- GPUを使った**高速で強力なエフェクト**
- VST3やLV2等の**音声エフェクト**に対応
- **Luaプラグインシステム**（パッケージ管理、宣言的パラメータ、権限制御付き）
- **Linux**、**Windows**、**macOS**に対応

> [!NOTE]
> Freya NLEは**GPU対応のグラフィックスアダプター**を必要とします。CPUレンダリングやソフトウェアレンダリングのモードはありません。プレビュー合成、書き出し、ハードウェアコーデックの高速化はすべてGPU上で動作します。Microsoft Basic Render Driver（WARP）のようなソフトウェアアダプターしか公開していないホストではFreya NLEは動作せず、起動時に「非対応」と報告します。

## ドキュメント

- [インストール](https://aviqtl.gt610.dpdns.org/guide/start-here/installation)
- [ユーザーガイド](https://aviqtl.gt610.dpdns.org/guide/start-here/)
- [ソースからのビルド](https://aviqtl.gt610.dpdns.org/developer/building)
- [開発者ドキュメント](https://aviqtl.gt610.dpdns.org/developer/)
- [よくある質問](https://aviqtl.gt610.dpdns.org/guide/help-and-reference/faq)
- [プロジェクトについて](https://aviqtl.gt610.dpdns.org/guide/start-here/about)

## エフェクトパッケージ

Freya NLE はモジュラーなエフェクトシステムを備えています。`effect-packages/` ディレクトリには、拡張システムを示す即利用可能なエフェクトパッケージが含まれています：

| パッケージ | タイプ | 内容 |
|-----------|--------|------|
| [weather-objects](../../effect-packages/weather-objects/) | オブジェクト | 雨、雪アニメーション |
| [color-effects](../../effect-packages/color-effects/) | エフェクト | 色合い調整エフェクト |
| [compute-effects](../../effect-packages/compute-effects/) | エフェクト | 計算シェーダーの彩度低下とぼかし |

これらのパッケージは、実用的な追加機能であると同時に、カスタムエフェクト作成のための開発者リファレンスとしても活用できます。詳細は [effect-packages/README.md](../../effect-packages/README.md) を参照してください。

## 関連リンク

Freya NLEは、多くの素晴らしいプロジェクトの上に成り立っています。

| プロジェクト | ライセンス | 役割 |
| :--- | :--- | :--- |
| AviUtl | 非自由 | リスペクト元 |
| AviQtl | AGPLv3 | 元のQt Quick版プロジェクト；上流の`aviqtl`ブランチ |
| NeoUtl | AGPLv3 | 原作者によるRust + egui + wgpu版 |
| Freya NLE | AGPLv3 | このプロジェクト — Qt Quick + QRhi + ECS から生まれた Rust + Slint + wgpu 版 |
| Carla | GPLv2+ | 音声エフェクト（VST3/LV2等）のホスト |
| FFmpeg | GPLv2+ | 動画・音声のデコード / エンコード |
| luna-core | MIT OR Apache-2.0 | プラグイン用のLua 5.1仮想マシン |
| Slint | GPLv3 | UIフレームワーク |
| Zrythm | AGPLv3 | 音声プラグイン実装の参考 |
| Remix Icon | Remix Icon License | シンボルアイコン |

## ライセンス

Freya NLEは[GNU Affero General Public License](https://www.gnu.org/licenses/agpl-3.0.txt)に基づいて公開されています。

Freya NLE内で使用されている[Remix Icon](https://remixicon.com/)は[Remix Icon License](https://raw.githubusercontent.com/Remix-Design/RemixIcon/refs/heads/master/License)に基づいて提供されています。
