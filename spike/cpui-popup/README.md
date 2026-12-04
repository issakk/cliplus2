# CPUI 探针（一次性原型，不是 ClipPlus）

这里只有一个窗口，用来把 `docs/cpui-evaluation.md` 里那几条「读代码定不了论」的假设按到真机上量一遍。它**不做**剪贴板、不做回贴、不读数据库——`rust/` 里的正牌应用一行没动。

## 怎么拿 exe

CI 编译，本机不编译：

- 固定地址（未登录也能下）：<https://github.com/issakk/cliplus2/releases/download/cpui-spike/ClipPlusCpuiSpike.exe>
- 或者点进 `cpui-spike` 那次 run 的 artifact：`ClipPlus-cpui-spike`

分支是 `cpui`，workflow 是 `.github/workflows/cpui-spike.yml`；每次 push 都重新发一次上面的 release 标签。

## 怎么试

1. 双击运行。**没有窗口**——它常驻在后台等热键，和真应用一样。
2. 按 **`Ctrl+Alt+Shift+C`** 唤起。故意跟正牌 ClipPlus 的 `Win+Alt+V` 错开，两个可以同时开着。
3. 再按一次收起；`Esc` 收起；点别处也收起。
4. 搜索框在最下面：**敲中文，用输入法选一次词**——这是最要紧的一条。看组字有没有下划线、候选窗跟不跟着光标、`Esc` 是取消组字还是收起窗口、回车是上屏还是直接粘贴。
5. `↑↓`、`PageUp/PageDown` 选行，`Enter` 假装粘贴（只关窗 + 记日志）。
6. 拖窗口边缘缩放，关掉再从别处唤起——位置应该还是上次那个（记住位置）。

## 该看什么

窗口第一行就是成绩单：

```
CPUI spike · 20000 / 20000 条 · 过滤 0.6 ms · 唤起 3 次 · p50 42 ms · p95 61 ms · 等热键
```

| 指标 | 含义 | 门槛（来自评估文档） |
| --- | --- | --- |
| p50 / p95 | 热键按下 → 新窗口第一帧开始绘制。**含**建窗与首帧光栅，**不含**首帧本身的绘制时间 | p95 < 60 ms |
| 过滤 | 2 万行全量重过滤一次的花费（每敲一个字跑一次） | — |
| 条数 | 命中 / 总数 | — |

每次唤起还会往 `%LOCALAPPDATA%\ClipPlus\cpui-spike.log` 追加一行：

```
summon 3: 42.3 ms (hotkey -> first frame)
```

汇总看 p95：`sort` 一下或用 `Get-Content ... | Select-String summon`。

## 已知没接 / 需要眼睛看的

- **鼠标点行选中没接**：CPUI 的 `ui.list` 只返回整块 `Response`，不给行级命中；要行级点击得用 `table` 或 `custom_area` 自己画。这一条本身就是迁移前要确认的 UI 缺口。
- **搜索结果是晚一帧的**：立即模式下搜索框画在列表之后，所以过滤在下一帧生效（60 Hz 下约 16 ms）。
- **首帧之外的白闪**：窗口是新建的，第一次显示前有没有一帧空框，只能用眼睛看。
- 位置记忆走的是 `Options::position` / `Ui::window_position` 的**逻辑像素**口径；如果 150% 缩放下每次唤起都往右下漂，说明这条不能照抄。
