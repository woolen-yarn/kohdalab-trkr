# KohdaLab TRKR 1.0.9

- Reject conflicting reuse of job IDs across clients, commands and target positions. / 依頼元・操作・目標位置が異なるジョブ ID の使い回しを拒否します。
- The GUI records operation IDs before dispatch and rejects duplicates across restarts when the history directory is retained. Use client.operation(request_id) from the same client and GUI session to look up a job. An acknowledgment does not establish completion. / GUI は操作前に要求 ID を保存します。履歴を保持すれば再起動後も重複実行を防げます。同じクライアントと GUI セッションでジョブを照会できます。受付だけでは完了を確認できません。
- Keep the history directory private. Records persist until removed. Do not reissue an uncertain operation. / 履歴は削除するまで残るため、保存先のアクセスを制限してください。結果が不明な操作は再送しないでください。

Software and simulated checks only. End-to-end hardware operation was not verified for this release. / 今回はソフトウェアと模擬環境で検証しました。実機を使った一連の動作は未確認です。

## Validation / 検証

Software validation covers Windows x64, macOS Apple Silicon and Ubuntu 24.04 x64, including simulated measurements. The hardware compatibility and operating guidance from prior releases applies. / Windows x64、macOS Apple Silicon、Ubuntu 24.04 x64で模擬測定を含むソフトウェア検証を行っています。実機の対応範囲と操作手順は従来の案内を参照してください。

Package checksums are available in the release assets. / パッケージのチェックサムは配布ページを参照してください。
