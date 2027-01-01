# 会话与远程配置

Zess 支持 Linux 和 Windows。

Windows x64 用户可从发布页下载 `zess-client-x86_64-pc-windows-msvc.zip`，解压后将 `zess.exe` 和 `runtime` 目录留在同一目录下。该压缩包自带 Rust 的语法资源。

## 启动和管理会话

`zess` 在当前 workspace 启动或连接会话，并打开终端界面。指定 `--workspace DIR` 可选择本地 workspace。

以下是独立的管理命令示例。`SESSION_ID` 从 `session list` 的输出取得；连接后先按 Ctrl-z 断开，再执行需要管理该会话的命令。

```sh
zess session list
zess session new --workspace /path/to/project
zess session attach --session SESSION_ID
zess session stop --session SESSION_ID
zess session restart --session SESSION_ID
```

`restart` 和 `stop` 分别作用于仍在运行的会话；不要先 stop 再用同一 ID restart。restart 后会产生新的 Session ID，请重新 list 再选择会话。`session list` 显示会话 ID、进程、连接与修改状态及 workspace；`list`、`new` 和 `stop` 支持 `--json`。`new [NAME]` 创建独立会话；名称已存在或未命名的 workspace 会话已存在时会报错。同一 workspace 有多个会话时，启动编辑器会提示选择。stop 在有未保存内容时拒绝停止。同协议服务的普通 restart 创建新会话，恢复普通文档（包括未保存的修改和无名草稿）、布局和位置，但不恢复撤销历史；未保存内容不会因此写入文件。当前终端有未保存文档时，可在编辑器中执行 `:restart-session`，但须先断开其他终端。外部 `session restart` 无法强制客户端同步，因此有未保存修改时须先断开所有终端。页面和评论草稿等不能恢复的修改会阻止普通重启；保存、发布或丢弃它们后才能继续。`--force` 会丢弃未保存内容。如果原服务不支持恢复或无法响应，新会话为空。远程会话也支持 `session restart --ssh HOST --session SESSION_ID`。Linux 上等待服务端进程退出依赖 Linux 5.3 或更新版本的 `pidfd_open` 支持。

如果客户端和已有会话的编辑协议不同，只要服务端支持跨版本管理，本地和 SSH 都可以用 `session stop` 或 `session restart` 管理该会话。默认情况下，跨版本停止或重启要求所有终端都已断开，且会话没有未保存的修改。满足这两个条件时，打开工作区或选择该会话会自动重启并连接。新会话沿用原工作区和名称，使用新的 Session ID。原服务支持恢复时，新会话重新打开已保存的文件并恢复布局和位置；旧服务不支持恢复时，新会话为空。撤销历史不会恢复。

如果仍有终端连接或修改尚未保存，打开会话时按 `N` 可保留原会话。要另开一个会话，在本地工作区运行 `zess session new NAME`，或用 `zess ssh HOST --new NAME DIR` 创建并连接远端会话。只有确认可以断开所有终端并丢弃未保存的修改时，才按 `Y` 强制重启，或给 `stop`、`restart` 加上 `--force`。

## 配置文件

普通配置写在 `init.w`。Linux 默认使用 `$XDG_CONFIG_HOME/zess`（未设置时为 `~/.config/zess`），Windows 通常使用 `%APPDATA%\zess`。Zess 在配置目录中依次查找 `init.w`、`init.wisp`，也可用 `--config FILE` 指定启动文件。本地启动时，这个文件为当前客户端和新建的本地会话提供语言配置。连接已有会话不会改写该会话的语言设置，客户端仍按本地启动文件加载语言配置。新客户端需要使用同一份自定义配置时，也要传入 `--config FILE`。SSH 的 `--config` 指向远端文件，仅在创建远端会话时使用，客户端仍读取本地启动文件。

在 `configure` 块内按类别和目标声明设置。字段名直接写名称，字段值是表达式。同一个文件可以有多个 `configure` 块，声明按顺序逐字段合并。嵌套对象递归合并，未声明的字段保留原值。标量和数组由后续声明整体覆盖。`options` 构造嵌套对象。

```wisp
configure
  editor
    theme "zed-one-dark"
    scroll-lines 5
    directory-page "git"
  text
    wrap-indicator "↪ "
  git
    sidebar-side "right"
  keys global (normal select)
    ("space" "g" "g") "git.sidebar"
  statusline files
    left '(mode " " title)
```

外层列表按顺序写出要按的键。如果某一步有多种按法，把这一步可选的键写在内层列表中。例如，按完 `C-w` 后，可以松开 Ctrl 再按 `h`，也可以按住 Ctrl 继续按 `h`。

```wisp
configure
  keys global (normal select)
    ("C-w" ("h" "C-h")) "focus-left"
```

这样，`C-w h` 和 `C-w C-h` 都会把焦点移到左侧。内层列表的第一项是主按法，其余是别名。按下 `C-w` 后，自动提示只列出 `h`。手动打开 Help 时，两种按法会列在同一行。

要单独改绑或解除其中一种按法，直接写完整序列，例如 `("C-w" "C-h") #f`。如果只解除 `C-w h`，自动提示会按声明顺序列出第一个仍然有效的按法 `C-h`。要同时解除两种按法，写 `("C-w" ("h" "C-h")) #f`。

任意位置都可以列出备选键。例如，`(("g" "G") ("h" "Left"))` 同时注册 `g h`、`g Left`、`G h` 和 `G Left`。同一位置的键必须互不重复。一条声明最多可以展开为 256 种按法。

按下前缀键后，Zess 默认只提示下一步可按的键。例如，按 `Space` 后，菜单用一行 `g  Git` 表示 Git 分组。再按 `g`，菜单会列出当前可用的 Git 操作。

在 `configure` 的 `which-key` 下设置自动提示。`enabled` 默认为 `#t`，设为 `#f` 可以关闭提示，组合键仍然有效。`expand-groups` 默认为 `#f`，设为 `#t` 时，菜单会直接列出所有后续按键序列，例如 `g g`。

```wisp
configure
  which-key
    enabled #t
    expand-groups #f
  help
    key-groups : options ("space g" "Git")
```

`help` 下的 `key-groups` 为分组指定名称。把完整前缀写在引号内，键名用空格分隔。

要在自动提示中隐藏单条绑定，在命令后加上 `(hide-in-which-key #t)`。这会隐藏这条声明中的所有按法。例如，下面的配置让 `Space g g` 仍然能打开 Git 侧栏。按下 `Space g` 后，菜单会省略这条绑定。如果一个分组下的所有绑定都已隐藏，菜单也会省略这个分组。

```wisp
configure
  keys global (normal select)
    ("space" "g" "g") "git.sidebar" (hide-in-which-key #t)
```

手动打开 Help 可以查看当前所有有效键位，包括自动提示中隐藏的按法。在普通模式或选择模式下按 `Space ?`，在代码操作列表中按 `A-?`（`Alt+?`）。

用 `zess .` 或 `zess DIR` 打开目录时，`directory-page` 默认为 `"files"`，显示文件树。设为 `"git"` 后，如果指定的目录是工作区根目录且位于 Git 工作树内，Zess 会打开 Git 侧栏和 Project Diff，并将焦点移到侧栏。即使仓库没有改动，也会打开这两个视图。目录不在 Git 工作树内，或指定的是当前工作区下的子目录时，Zess 仍显示该目录的文件树。

这个选项使用会话的配置，重载后从下次打开目录起生效。仅指定 `--workspace`、打开文件或恢复会话时，Zess 不会根据这个选项切换页面。按 `Space e` 或执行 `:files` 仍可打开文件树。

在文件树中，`d` 只标记删除。用 `:w`、`:wq` 或 Stack Manager 应用包含递归删除目录的计划前，Zess 默认要求确认。取消后，计划、磁盘内容和页面保持不变。普通文件删除不会因此额外询问。确认提示使用 `keys confirmation prompt` 的键位，默认按 `Enter` 确认，按 `Esc` 取消。

可以在 `configure` 下按 Action 关闭确认，例如同时关闭目录删除和推送确认。

```wisp
configure
  action files.delete
    confirm #f
  action git.push
    confirm #f
```

`git.amend-no-edit` 也可以单独设置。支持确认的 Action 才接受 `confirm` 布尔值，这三个 Action 默认都为 `#t`，同一 Action 的所有入口共享设置。也可以用 `action (git.push git.amend-no-edit)` 批量选择，声明只合并显式设置的字段。

文本缓冲区默认开启软换行，并用 `↪ ` 标记续行。长行会随窗口宽度折行显示，文件内容保持不变。`wrap-indicator` 可设为其他可打印文本，空字符串 `""` 会隐藏标记但保留软换行。设置 `soft-wrap #f` 可关闭软换行。

续行标记使用 `ui.virtual.wrap` 主题角色，可在当前主题中调整其前景色。

文本行号按模式显示。默认 `normal` 和 `select` 使用相对行号，`insert` 使用绝对行号。可以在 `text` 下单独设置模式。下面的配置让选择模式显示绝对行号。

```wisp
configure
  text
    line-number : options (select "absolute")
```

`line-number` 按模式合并，值为 `"relative"` 或 `"absolute"`。模式名可以自定义，未配置的模式使用绝对行号。切换模式或焦点时，行号会自动更新。主光标所在行始终显示文件的真实行号，非活动栏使用绝对行号。相对行号按逻辑行计数，不计续行和对齐空白。在多文件视图中，只计算当前文件内光标可移动到的文本行。

Git 侧栏和提交文件页都按目录树显示文件。上面的设置把 Git 侧栏放在右侧。多个视图共用一组设置时，可将它们写在一起，例如 `(git-sidebar git-commit-files)`。动态目标可用 `,kinds` 引用表达式的值。

分栏 Diff 用空格填充左右两栏对齐时缺少的行，填充区域默认沿用正文背景色。要显示斜纹，可在 `init.w` 中加入以下设置。

```wisp
configure
  diff
    filler-char "╱"
```

`filler-char` 必须是只占一个终端单元格的单个字符。用 `theme zed-one-dark diff.filler` 的 `fg` 和 `bg` 可以分别调整斜纹颜色和底色。

键位按作用域、模式和按键序列合并，值为 `#f` 时解除该绑定。其余布尔字段中的 `#f` 表示关闭。状态栏按 `left`、`center`、`right` 分别设置，空列表 `'()` 清空指定区域。

`aliases` 以别名为键、命令名为值。`mode-labels` 和 `status-formats` 分别设置模式名称和状态文本模板。`theme zed-one-dark diff.added` 可单独指定该角色的 `fg` 或 `bg`。

启动文件可以计算普通设置的字段值，也可以在顶层用 `require` 加载模块。模块名不带文件后缀，例如 `require "languages"` 加载配置目录中的 `languages.w`。只有显式 `require` 才会应用模块中的配置，文件可以任意命名。独立模块使用配置语法前，先写 `require "zess/config"`，然后使用同样的 `configure` 块。每次加载时，依赖模块先于导入方初始化，每个模块只初始化一次。扩展可以用 `register-command`、`register-buffer`、`register-event` 注册命令、Buffer 和事件回调。

`configure` 只在加载配置时生效。执行 `:config-reload` 会从内置默认值重新加载启动文件和模块，未再声明的普通设置恢复配置默认值。如果你在当前会话中用 `:theme NAME` 手动选择了主题，重载后仍会显示你选择的主题。配置校验失败时，当前设置保持不变。扩展在运行时可用 `configure-view` 更新当前视图，已安装的全局配置不会随之改变。

### 语言配置

普通模式和选择模式下，按 `Space f` 或执行 `:format`、`:fmt` 可以格式化光标所在源文件的全文，包括未保存的内容。Zess 优先使用语言配置指定的外部格式化程序，通过标准输入和标准输出传递内容。外部程序在 20 秒内没有返回结果时，Zess 会取消任务，不会自动改用语言服务器。没有配置外部程序时，使用支持文档格式化的语言服务器。格式化不会自动保存或暂存，可以整体撤销。

语言服务器支持代码操作时，按 `Space a` 或执行 `:code-action`，查看光标所在位置或主选区可用的操作。输入文字筛选，用上下方向键选择。按 `Enter` 或双击直接执行，按 `A-?` 查看当前键位，按 `Esc` 关闭列表。格式化和代码操作都支持普通文件、可编辑片段，以及 Git Diff 中可编辑的工作树来源。只读快照不提供这两项操作。

如果代码操作同时包含文本改动和命令，Zess 会先应用全部改动，再执行命令。在普通编辑页或 Git Diff 中，如果只改动当前文件，Zess 会沿用当前页面。在工作区搜索或引用结果页中执行格式化或代码操作，改动会显示在新的多文件编辑页中。在项目编辑结果页中，只有全部改动都落在光标所在的片段内，Zess 才会沿用当前页面。其他改动会显示在新的多文件编辑页中。

应用文本改动不会自动保存文件。执行 `:w` 时，Zess 会写入当前文档的全部内容，包括执行代码操作前尚未保存的修改。

语言服务器支持行内提示时，普通模式和选择模式下按 `Space i` 或执行 `:toggle-inlay-hints`，可以显示或隐藏类型、参数名等提示。提示不会写入文件。

行内提示默认关闭。要默认开启，在 `init.w` 中加入以下设置。

```wisp
configure
  text
    inlay-hints #t
```

语言、语言服务器和语法配置可以直接写在 `init.w` 中，也可以放在显式加载的模块中。以下示例可放在 `languages.w`，并从 `init.w` 用 `require "languages"` 加载。

```wisp
require "zess/config"

configure
  language rust
    indent
      options
        tab-width 2
        unit "  "
  language-server rust-analyzer
    config
      options
        check : options (command "clippy")
```

`language`、`language-server`、`grammar` 和 `use-grammars` 必须写在顶层 `configure` 块内，并使用静态数据，不能依赖执行脚本。可使用 `array` 声明数组，用 `options` 声明嵌套对象。`grammar rust` 的 `source` 接受包含本地 `path` 或远程 `git`、`rev` 和可选 `subpath` 的对象。`use-grammars` 接受一个 `only` 或 `except` 名称数组。

语言设置在加载语言资源时读取。修改后请重新启动使用这些资源的 Zess 进程。`:config-reload` 重载普通设置和扩展，语言设置在重启后生效。语言配置无效时，编辑器报告错误并使用内置语言设置。原有的用户 `languages.toml` 已停止读取。

## 退出与会话保留

客户端关闭最后一个未修改的无名草稿时退出。以下设置控制正常退出后是否保留会话。

```wisp
configure
  session
    on-client-exit "stop-if-unused"
```

`on-client-exit` 接受 `keep` 或 `stop-if-unused`，默认 `stop-if-unused`。正常退出的客户端连接释放后，服务端确认没有其他活动客户端且会话没有未保存内容时停止。设置为 `keep` 时，正常退出也保留会话。意外断连和 Ctrl-z 始终保留会话。

`:exit` 显式请求停止会话；停止仍受未保存内容约束。

原 `on-quit` 和 `on-last-view` 编辑器选项已移除，请从配置中删除。

## 语法资源

从源码执行 `cargo run -- src/main.rs` 时，Cargo 会准备 Rust 语法资源。首次构建需要 Git、网络和目标平台的 C/C++ 工具链。设置 `ZESS_DISABLE_AUTO_GRAMMAR_BUILD=1` 可跳过这一步。

Zess 优先使用 `ZESS_RUNTIME` 指定的目录。未设置时，Zess 使用可执行文件旁的 `runtime` 目录。如果该目录也不存在，Zess 先查找用户缓存中的资源，再查找 Cargo 构建生成的资源。语法资源按需加载，缺失时文件仍可作为纯文本编辑。

使用 `zess --grammar fetch GRAMMAR` 获取其他语法，再用 `zess --grammar build GRAMMAR` 生成动态库并安装查询文件。语法工具独立于编辑器和插件运行，只从默认启动文件及其 `require` 的模块静态读取 `grammar` 来源和 `use-grammars` 选择，不执行插件或普通设置，也不接受 `--config`。因此语言和语法配置不能依赖运行时计算的值。

在启动文件顶层的 `configure` 块中，可以选择要处理的语法。

```wisp
configure
  use-grammars
    only : array "rust" "wisp"
```

也可以用 `except` 排除语法。命令显式指定语法名时，指定的语法覆盖 `only` 或 `except` 的选择。语法工具使用 `ZESS_RUNTIME`、可执行文件旁的 `runtime` 或用户缓存目录作为安装位置。SSH 会话的语言配置由远端会话读取，本地客户端的语法资源使用本地主机的配置和资源。

## 剪贴板

普通 `space-y` 使用 `+` 系统剪贴板。Linux 上的 `*` 使用本机 PRIMARY selection。Windows 上的 `*` 保存在当前 Zess 客户端内，重连和切换会话时保留，退出客户端时清除。

在文本来源中，按 `Ctrl-y n` 复制带扩展名的文件名。按 `Ctrl-y W` 复制光标下连续的非空白文本，例如 `crate::Thing`，光标位于空白处时不复制内容。按 `Ctrl-y r` 或 `Ctrl-y Ctrl-r` 复制工作区相对路径及连续选区的源文件行号，例如 `src/main.rs:42-58`。单行使用 `src/main.rs:42` 格式。在 Diff 中，选区必须位于同一文件的同一侧。跨文件或混选新旧两侧时，剪贴板保持不变。

按 `Ctrl-y w` 直接复制光标下的单词。按 `Ctrl-y s` 时，如果来源是已同步的真实文档，且配置名为 `clangd` 的语言服务器已就绪，Zess 会尝试复制限定名，例如 `api::User::save`。缺少支持、返回多个结果、信息不完整、超时或来源是只读基线时，复制原单词。也可以保持 Ctrl 按下，使用 `Ctrl-y Ctrl-w` 或 `Ctrl-y Ctrl-s`。

Linux 终端普通复制通过 OSC 52 交给终端，需终端支持并允许该操作。读取使用本机 provider：Wayland 使用 `wl-paste`，X11 使用 `xclip` 或 `xsel`。读取或写入失败时界面显示错误。远程会话使用客户端机器的剪贴板和 provider。

## Git 差异

按 `Space g g` 打开 Git 侧栏和项目差异，再按一次关闭侧栏。侧栏已显示时，可用 `:git.sidebar.focus` 将焦点移回侧栏。按 `Space g h` 浏览提交历史。

提交历史通过短哈希的样式显示推送状态。相对于本机记录的推送目标，未推送的提交使用 `git.unpushed` 强调并加粗，已推送的提交使用 `git.pushed` 次要样式，状态未知时使用默认样式。右侧条目数前的 `↑N` 和 `↓N` 分别表示领先和落后的提交数，只在对应数量非零时显示。这些状态依据 Git `@{push}` 的本地跟踪记录，打开历史时不会联网。无法判断推送目标时，详情会说明原因。

在 Git 工作区侧栏的普通模式或选择模式下，可以直接按 `P` 推送、`p` 拉取、`f` 获取、`c` 提交、`A` 修改上次提交并编辑消息，或按 `X` 修改上次提交并沿用原消息。选中文件具备操作条件时，按 `a` 暂存并移到下一个未暂存文件，按 `u` 取消暂存，按 `r` 并确认后丢弃工作区改动。以上操作仍可通过 `Space g` 加相同的末键执行。

按 `Space g P` 或执行 `:git push` 推送时，默认需要确认。`:git push` 也支持 `-u` 或 `--set-upstream`。按 `Space g X` 或执行 `:git commit --amend --no-edit` 时也默认需要确认。普通 `--amend` 仍会打开提交消息编辑。这两项确认可分别通过 `git.push` 和 `git.amend-no-edit` Action 配置，并使用与文件树相同的 `keys confirmation prompt` 键位。

在侧栏按 `J`、`K` 向下、向上滚动关联的项目差异，按 `H`、`L` 向左、向右滚动超出窗口宽度的内容。按键前可输入滚动行数或列数。滚动时焦点和选中的文件保持不变。

项目差异和历史提交的文件预览都使用内置差异视图。默认左右分栏，空间不足时自动合并为单栏。按 `Space g v` 切换布局，按 `Space g s` 切回分栏。

在项目差异里，按 `Space g a` 暂存。无选区时操作当前变更块，成功后光标移到下一处未暂存的改动。有选区时只暂存选区内未暂存的行，成功后从选区末尾移到下一处未暂存的改动。单文件 `:git.diff` 也支持选区暂存后的跳转。下一处改动可能在同一块内，在项目差异中还可能位于下一个文件。

当前块已暂存时，直接前进，不写入。选区内只有已暂存行、未改动的上下文，或两者混合时，清除选区并直接前进，不写入。没有下一处未暂存的改动时，光标留在原位。按 `Space g u` 取消暂存，操作范围同样由当前块或选区决定，完成后不自动前进。

## 编写插件

### 注册命令、API 和事件

在配置目录中创建 `.w` 模块，并从 `init.w` 用 `require` 加载。`register-plugin` 为插件分配身份；注册成员时传入这个身份。原生插件和脚本插件共用命名空间，插件名不能重复。命令和 API 可以同名，调用时都使用 `插件名@成员名`。

下面的模块注册一个计数器。保存为 `counter.w`，在 `init.w` 中加入 `require "counter"`，加载后执行 `:counter@increment`，状态栏会显示新的计数。

```wisp
register-plugin "counter"
  lambda : plugin
    register-api plugin "increment"
      lambda : ignored
        plugin-transaction plugin
          lambda : tx
            let
              : next : + 1 : transaction-get tx 'count 0
              transaction-set! tx 'count next
              publish plugin "changed" next
              . next
    register-command plugin "increment" 'workspace "Increment counter"
      lambda : input
        api-call "counter@increment" #f
subscribe-event "counter@changed"
  lambda : count
    . null
```

`register-api` 的回调接收一个参数，`api-call` 返回回调结果；它也可以调用原生插件的 API。`publish` 发布插件事件，`subscribe-event` 订阅完整事件名。事务中的事件在提交后发送；订阅者失败不会撤销已提交的事务。`register-event` 和 `event-emit` 则用于按名称调用单个事件处理函数。

`plugin-state` 读取插件在当前 Session 的状态，`plugin-transaction` 中用 `transaction-get` 和 `transaction-set!` 一起更新状态。事务失败时状态和待发布事件都不会提交；事务内不能嵌套事务或执行宿主副作用。插件状态和事件参数须使用可复制的数据，不能使用过程等运行时句柄。带批次 ID 的事务还要求 payload 和 update 返回值使用可复制的数据。需要对重试去重时，使用 `plugin-transaction plugin batch-id payload update`：同一插件的非空字符串 batch ID 和相同 payload 返回原结果，不再执行 update；同一 ID 对应不同 payload 会报错。配置重载时，同名插件继承原有状态和批次回执；Session 结束后这些数据不保留。

### 操作当前页面和共享草稿

命令可以读取调用它的当前文档或数据页。文本页的 `selection` 是文本选区；数据页的选区可通过 `zess/buffer` 的 `selection-primary` 和 `selection-selected` 读取 item ID。以下模块在文本页中把当前选区替换成 `example`；保存为 `example-edit.w`，加载后在文本页执行 `:example-edit@replace`，可用一次撤销恢复。

```wisp
register-plugin "example-edit"
  lambda : plugin
    register-command plugin "replace" 'workspace "Replace selection"
      lambda : input
        let
          : selected : selection : current-page
          edit : replace selected "example"
```

用 `snapshot (page-buffer (current-page))` 取得当前文档快照。`snapshot-text`、`snapshot-version` 和 `snapshot-readonly?` 读取快照；`snapshot-range snapshot start end` 按从 0 开始的字符偏移创建范围，包含 start、不包含 end。`selection-text`、`selection-ranges` 和 `selection-primary-index` 读取文本选区。`track-selection` 返回跟踪句柄，随后在同一 Buffer 中用 `tracked-selection` 取得原选区随编辑移动后的位置。`edit` 接收一个 `replace` 或它们组成的列表；同一命令中的编辑都基于命令开始时的快照，一次提交、一次撤销。范围须来自当前版本，过期、重叠、越界或只读时编辑失败。

需要保留代码来源时，用 `selected-lines` 包装命令处理函数，再从输入的 `selected_lines` 取得引用；`request-open-source` 使用该引用返回来源。将下面的代码加入已加载模块，在文本或 Diff 中选择同一文件、同一侧的连续代码行，执行 `:remember-source`；之后执行 `:revisit-source` 返回该位置。

```wisp
require "zess/ui"
define saved-source #f
register-command "remember-source" 'workspace "Remember source"
  selected-lines
    lambda : input
      set! saved-source : get input 'selected_lines
      . null
register-command "revisit-source" 'workspace "Revisit source"
  lambda : input
    request-open-source saved-source
```

插件可按 key 打开 Session 内共享的草稿。下面保存为 `notes-example.w` 并加载，执行 `:notes-example@edit` 打开草稿，输入后用 `:w` 调用保存 API；关闭草稿后执行 `:notes-example@release` 释放它。

```wisp
register-plugin "notes-example"
  lambda : plugin
    register-api plugin "save"
      lambda : draft
        plugin-transaction plugin
          lambda : tx
            transaction-set! tx 'text : draft-text draft
            transaction-set! tx 'id : draft-id draft
            transaction-set! tx 'version : draft-version draft
    register-command plugin "edit" 'workspace "Edit note"
      lambda : input
        request-open-draft plugin "note" "" "save"
    register-command plugin "release" 'workspace "Release note"
      lambda : input
        request-release-draft plugin "note"
          plugin-state plugin 'id 0
          plugin-state plugin 'version 0
```

`request-open-draft` 接收插件身份、key、初始文本、保存 API 的成员名和可选 context。key 不能为空或全为空白。相同插件和 key 重新打开同一草稿，初始文本和 context 只在创建时生效，保存 API 必须相同。保存 API 接收快照，可用 `draft-key`、`draft-text`、`draft-id`、`draft-version` 和 `draft-context` 读取。`:q!` 只关闭当前终端的草稿视图，未保存的改动仍可重新打开。插件通过 `request-release-draft` 显式释放已保存且已关闭的草稿，并提供匹配的 ID 和版本。移除已保存草稿的保存 API 前，须在所有终端关闭草稿并释放它，否则配置重载会失败。

插件用 `register-buffer` 注册的数据页会在同一插件的事务改变状态后刷新。用 `register-notification plugin callback` 注册状态通知，回调不接收参数，返回文本或 `#f`；同一插件的事务改变状态后会重新计算通知。通知回调只读取状态，不执行修改。

## 评论与 Agent 协作

在文本或 Diff 中，将光标放在要讨论的原始代码行上，或选中同一文件、同一侧的连续代码范围，然后执行 `:comment`。Zess 会冻结当时的引用并打开评论草稿。输入正文后按 `Esc`，执行 `:w` 或 `:wq` 将草稿保存到当前终端的队列并关闭输入层，也可以执行 `:q!` 放弃当前输入。执行 `:review-send` 一次发布队列中所有已保存的评论和回复。主动按 `Ctrl-z` 断开或正常切换 Session 后，未发布的评论交给同一 Session 下一位新接入的交互终端，已有终端看不到这些草稿。意外断线时，草稿留给原终端重连。CLI 看不到草稿，也不会接走草稿。

执行 `:review` 打开讨论收件箱。选择讨论后按 `Enter` 将当时已有的消息标为已读，按 `r` 编辑回复，按 `g f` 定位到引用位置。每次定位都会核对来源、行号和原文，已打开文档的内容有冲突时也会取消跳转。回复同样须先按 `Esc`，用 `:w` 或 `:wq` 保存并关闭输入层，再执行 `:review-send` 发布。后台收到回复时不会抢走焦点。代码位置发生变化时，讨论仍保留原始引用。已发布的讨论只存在于当前 Session，Session 结束后不会保留。

底部空闲时默认显示未读讨论数。要关闭提示，可以在 `init.w` 中加入以下设置。

```wisp
configure
  editor
    review-notifications #f
```

Agent 可以通过 CLI 读取和发布讨论，无需先断开已连接的终端。先从 JSON 输出中选择目标会话的 `session_id`，再查询讨论。

```sh
zess session list --json
SESSION_ID='替换为目标 session_id'
zess session call --session "$SESSION_ID" --json review list
zess session call --session "$SESSION_ID" --json review show C1
```

查询远程会话可执行 `zess session list --ssh HOST --json`。远程 `session call` 也要加 `--ssh HOST`，放在 `review` 之前。`list` 和 `show` 的结果中，`next` 非 `null` 时表示还有下一页。将它作为末尾参数继续查询，例如 `review list 32` 或 `review show C1 32`，直到 `next` 为 `null`。

新讨论按一份原始代码范围独立发布。下面的示例引用工作区文件的第 1 行。发布前将路径、行号和 `code` 换成实际来源及其原文，包括原文的行尾换行。Agent 自行提供摘录，创建讨论时不会读取文件核对原文，每次跳转时才会核对。行号从 1 开始，范围包含首尾两行。`role` 和 `model` 是 Agent 自报身份。`add` 成功后返回讨论 ID，回复时请将示例中的 `C1` 换成返回的 ID，以免回复到已有讨论。

```sh
printf '%s\n' '{"source":{"kind":"document","path":"src/main.rs"},"start_line":1,"end_line":1,"code":"fn main() {\n","body":"这里需要处理错误。","role":"reviewer","model":"example-model"}' |
  zess session call --session "$SESSION_ID" --json --stdin review add

printf '%s\n' '{"body":"已确认这个问题。","role":"reviewer","model":"example-model"}' |
  zess session call --session "$SESSION_ID" --json --stdin review reply C1
```

`source.kind` 可用 `document`、`worktree`、`index`、`head` 或 `commit`。路径相对于 workspace。`document` 可引用未保存的文档内容，`worktree` 表示磁盘内容。`index` 来源可指定 `representation`。省略或使用 `blob` 时引用原始 blob，使用 `worktree` 时引用应用工作树过滤器后的 Index 内容，原始换行可能因此改变。引用提交中的代码时，`commit` 来源还需提供完整的 Git commit ID，例如 `{"kind":"commit","path":"src/main.rs","commit":"完整提交 ID"}`。每条回复只需提供正文和自报身份。后续可用讨论 ID 查看或回复。

## SSH

```sh
zess ssh my-host /path/to/project -- src/main.rs
zess ssh --ssh-port 2222 alice@my-host 'project with spaces'
zess ssh my-host --session review -- notes.txt
zess ssh my-host --new review /path/to/project -- notes.txt
zess session list --ssh my-host
```

`zess ssh [USER@]HOST [DIR]` 按远端工作区选择会话。`DIR` 默认是 `.`，相对目录从远端 SSH 代理的工作目录解析。没有匹配的会话时创建新会话，有多个匹配时显示选择器。`--config FILE` 指向创建会话时读取的远端配置。

`zess ssh [USER@]HOST --session NAME|ID` 连接指定的现有会话。可使用会话名称或 `zess session list --ssh HOST` 显示的标识。使用 `--session` 时省略 `DIR` 和 `--config`。`--` 后可列出要打开的远端文件，相对文件路径从该会话的工作区解析。路径含空格时请加引号。

`zess ssh [USER@]HOST --new NAME [DIR]` 创建指定名称的会话并附着。远端已有同名会话时会报错，即使该会话位于另一个工作区。省略 `DIR` 时使用远端 SSH 代理的工作目录。

HOST 可以是 SSH 配置别名。Zess 使用本机 `ssh` 及其有效配置、known_hosts 和认证方式。可用 `--ssh-config`、`--ssh-identity`、`--ssh-user`、`--ssh-port` 和 `--ssh-jump` 指定连接参数。主机密钥的确认与拒绝取决于该配置中的 [`StrictHostKeyChecking`](https://man.openbsd.org/ssh_config#StrictHostKeyChecking) 等选项。远端登录和 shell 启动脚本不得向标准输出打印 banner。

`zess ssh://[USER@]HOST[:PORT]/WORKSPACE`、`zess --ssh HOST --remote-workspace PATH` 和 `zess session attach --ssh HOST --session NAME|ID` 仍可使用。打开本地名为 `ssh` 的文件可用 `zess -- ssh`。

已有远端会话的编辑协议与当前版本不同时，参见[启动和管理会话](#启动和管理会话)。打开尚不支持跨版本管理的协议 4 至 10 会话时，Zess 也会尝试重启已断开且没有未保存修改的会话。协议 4 至 6 通过独占连接防止其他终端同时接入，协议 7 至 10 则遵循旧服务端的退出策略，服务端可能保留原会话。

Zess 自动探测远端平台，支持 Linux x86-64 和 Windows x86-64。发布版客户端优先使用远端已校验的同版本服务端缓存。没有可用缓存时，客户端通过 HTTPS 下载对应的发布产物，再通过 SSH 上传和安装。

Linux 服务端压缩包附带 Rust 语法资源。Windows 服务端产物为单独的可执行文件，远端的大纲和语法上下文需要在该主机上准备语法资源。终端的语法高亮使用客户端所在主机的语法资源。

可通过 Server release 工作流发布配对产物。预览版使用类似 `0.1.0-dev.42` 的版本，正式版使用 Cargo 工作区版本。

从 Git 源码开发时，用 SSH 登录用户在远端 Zess 仓库根目录执行 `cargo install --path . --force`，然后在本地启动客户端。

```sh
cargo run -- ssh my-host /path/to/project
```

开发版客户端优先查找远端的 `~/.cargo/bin/zess`（Windows 上是 `%USERPROFILE%\.cargo\bin\zess.exe`），再搜索非交互 SSH 命令的 PATH。自定义 Cargo 安装路径时，将其 bin 目录加入远端 SSH 的 PATH。

客户端和 SSH 代理必须使用相同的协议版本，才能查询、管理或连接远端会话。进入编辑界面还要求会话服务端的编辑协议与客户端一致。同一协议版本允许不同 Git 提交的构建互连。协议不匹配时，可根据错误中的协议版本和构建标识判断需要更新哪个构建。

在 SSH 会话中，输入、选区和剪贴板由本地客户端处理。文本修改同步到远端 Session，保存写入远端文件，Git 命令在远端工作区执行。SSH 的连接选项参见 [OpenSSH ssh 手册](https://man.openbsd.org/ssh) 和 [ssh_config 手册](https://man.openbsd.org/ssh_config)。

Windows PowerShell 中路径含空格时请引用，例如 `zess --workspace "C:\Users\Alice\My Project"`。终端界面需要可交互终端。默认 `Ctrl-z` 从终端断开。`:q` 关闭当前编辑窗格，关闭最后一个编辑窗格时会检查整个会话是否有未保存内容。检查通过后退出客户端。
