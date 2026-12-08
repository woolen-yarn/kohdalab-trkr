# KohdaLab TRKR 1.0.8

## Changes / 変更点

- Replace the fixed TC × 4 button with Settle. It fills the editable post-move wait from the selected lock-in’s reported output filter slope and time constant. / 固定の TC × 4 を Settle に変更しました。選択したロックインから取得した出力フィルタの勾配と時定数を使い、移動後の Wait 欄に待ち時間を入力します。
- For the SR7265, the recommendation allows a full FIR averaging window across all stages. Other models use a 1% residual estimate for cascaded low-pass stages. / SR7265 は FIR フィルタ全段の平均化窓を考慮します。他の機種では低域フィルタを直列モデルとし、ステップ応答の残差が1%になる時間を目安にします。
- Update serde_json to address two RustSec advisories. / RustSecの勧告2件に対応するため、serde_jsonを更新しました。

## Validation / 検証

Software validation covers Windows x64, macOS Apple Silicon and Ubuntu 24.04 x64, including simulated measurements. The hardware compatibility and operating guidance from prior releases applies. / Windows x64、macOS Apple Silicon、Ubuntu 24.04 x64で模擬測定を含むソフトウェア検証を行っています。実機の対応範囲と操作手順は従来の案内を参照してください。

Package checksums are available in the release assets. / パッケージのチェックサムは配布ページを参照してください。
