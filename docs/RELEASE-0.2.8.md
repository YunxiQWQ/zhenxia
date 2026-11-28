# 帧匣 Zhenxia v0.2.8

- 修复使用 Win+V 后 Windows 键可能卡在按下状态的问题。左右 Win 键由系统处理，快捷键长按期间只触发一次。打开历史后快速按回车时，自动粘贴会短暂等待 Win 键松开。
- 普通无标注框选只编码选中区域，减少整屏编解码造成的等待和临时分配。F1 唤起沿用原有流程。

## 下载与升级

- 安装版 `Zhenxia-0.2.8-windows-x64-setup.exe` 支持原位升级，保留历史记录、设置和离线 OCR／翻译组件。
- 便携版 `Zhenxia-0.2.8-windows-x64.zip` 解压后运行。更新前先退出应用，替换程序文件时保留原有 `portable.txt` 和 `data`。
- 安装版与便携版之间不支持数据迁移。发行包使用系统 WebView2 Runtime。按需下载离线组件。
- 附带与版本标签对应的源码 ZIP 和 `SHA256SUMS.txt`。

项目采用 GPL-3.0-only。上游来源和许可见 `LICENSE-NOTICES.md`、`THIRD-PARTY-NOTICES.txt` 和 `LICENSES/`。
