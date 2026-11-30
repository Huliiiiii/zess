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

`restart` 和 `stop` 分别作用于仍在运行的会话；不要先 stop 再用同一 ID restart。restart 后会产生新的 Session ID，请重新 list 再选择会话。`session list` 显示会话 ID、进程、连接与修改状态及 workspace；`list`、`new` 和 `stop` 支持 `--json`。`new [NAME]` 创建独立会话；名称已存在或未命名的 workspace 会话已存在时会报错。同一 workspace 有多个会话时，启动编辑器会提示选择。stop 在有未保存内容时拒绝停止；`--force` 丢弃这些修改。restart 创建新的空会话，已保存文件保留，原会话的未保存内容、布局和撤销历史不会保留。远程会话也支持 `session restart --ssh HOST --session SESSION_ID`。Linux 上等待服务端进程退出依赖 Linux 5.3 或更新版本的 `pidfd_open` 支持。

## 退出与会话保留

将以下内容写入 Wisp 配置文件。默认依次查找配置目录下的 `zess/init.w`、`zess/init.wisp`；也可用 `--config FILE` 指定文件。Windows 通常使用 `%APPDATA%\zess\init.w`，Linux 使用 `$XDG_CONFIG_HOME/zess/init.w`（未设置时为 `~/.config/zess/init.w`）。远程连接时配置文件位于远端。

客户端关闭最后一个未修改的无名草稿时退出，服务端默认在没有其他活动客户端和未保存内容时停止。通过 `set-session-options!` 设置客户端正常退出后的会话策略：

```wisp
set-session-options! : obj 'on-client-exit 'stop-if-unused
```

`on-client-exit` 接受 `keep` 或 `stop-if-unused`，默认 `stop-if-unused`。正常退出的客户端连接释放后，服务端确认没有其他活动客户端且会话没有未保存内容时停止。设置为 `keep` 时，正常退出也保留会话。意外断连和 Ctrl-z 始终保留会话。

`:exit` 显式请求停止会话；停止仍受未保存内容约束。

原 `on-quit` 和 `on-last-view` 编辑器选项已移除，请从配置中删除。

## 语法资源

从源码执行 `cargo run -- src/main.rs` 时，Cargo 会准备 Rust 语法资源。首次构建需要 Git、网络和目标平台的 C/C++ 工具链。设置 `ZESS_DISABLE_AUTO_GRAMMAR_BUILD=1` 可跳过这一步。

Zess 优先使用 `ZESS_RUNTIME` 指定的目录。未设置时，Zess 使用可执行文件旁的 `runtime` 目录。如果该目录也不存在，Zess 先查找用户缓存中的资源，再查找 Cargo 构建生成的资源。语法资源按需加载，缺失时文件仍可作为纯文本编辑。

使用 `zess --grammar fetch GRAMMAR` 获取其他语法，再用 `zess --grammar build GRAMMAR` 生成动态库并安装查询文件。语法工具使用 `ZESS_RUNTIME`、可执行文件旁的 `runtime` 或用户缓存目录作为安装位置。

## 剪贴板

普通 `space-y` 使用 `+` 系统剪贴板。Linux 上的 `*` 使用本机 PRIMARY selection。Windows 上的 `*` 保存在当前 Zess 客户端内，重连和切换会话时保留，退出客户端时清除。

Linux 终端普通复制通过 OSC 52 交给终端，需终端支持并允许该操作。读取使用本机 provider：Wayland 使用 `wl-paste`，X11 使用 `xclip` 或 `xsel`。读取或写入失败时界面显示错误。远程会话使用客户端机器的剪贴板和 provider。

## Git diff pager

```wisp
set-view-options! 'git : obj 'diff-pager : obj 'program "delta" 'args : list "--paging=never"
```

`diff-pager` 是包含非空 `program` 字符串和可选 `args` 字符串数组的对象；省略 `args` 时使用空数组。对历史提交文件视图可同样配置 `git-commit-files`。程序直接以参数数组启动；旧的 shell 命令字符串不再接受。未设置时 Zess 不启动 pager，也不读取 `GIT_PAGER`、`pager.diff`、`core.pager` 或 `PAGER` 来选择 pager。

示例要求 `delta` 已安装在会话所在主机，且位于启动 daemon 时的 PATH。Zess 在会话所在主机的仓库目录启动该程序，将 diff 写入其标准输入，并解析标准输出中的 UTF-8 和 ANSI 样式后展示。示例中的 `--paging=never` 让 delta 直接输出，而不等待交互式翻页。源码跳转和 hunk 导航依赖可靠的行映射；渲染程序提供的映射不足时，不能假定展示行对应源码。程序启动失败、返回非零状态或输出非 UTF-8 时，渲染报告错误。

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

协议 7 客户端连接已断开且没有未保存内容的协议 4 至 6 会话时，会自动重启会话并继续连接。有终端连接或未保存内容时，可在连接界面确认强制重启。强制重启会断开其他终端并丢弃未保存内容。

Zess 自动探测远端平台，支持 Linux x86-64 和 Windows x86-64。发布版客户端优先使用远端已校验的同版本服务端缓存。没有可用缓存时，客户端通过 HTTPS 下载对应的发布产物，再通过 SSH 上传和安装。

Linux 服务端压缩包附带 Rust 语法资源。Windows 服务端产物为单独的可执行文件，远端的大纲和语法上下文需要在该主机上准备语法资源。终端的语法高亮使用客户端所在主机的语法资源。

可通过 Server release 工作流发布配对产物。预览版使用类似 `0.1.0-dev.42` 的版本，正式版使用 Cargo 工作区版本。

从 Git 源码开发时，用 SSH 登录用户在远端 Zess 仓库根目录执行 `cargo install --path . --force`，然后在本地启动客户端。

```sh
cargo run -- ssh my-host /path/to/project
```

开发版客户端优先查找远端的 `~/.cargo/bin/zess`（Windows 上是 `%USERPROFILE%\.cargo\bin\zess.exe`），再搜索非交互 SSH 命令的 PATH。自定义 Cargo 安装路径时，将其 bin 目录加入远端 SSH 的 PATH。

连接要求客户端、SSH 代理和会话服务端的协议版本相同。同一协议版本允许不同 Git 提交的构建互连。协议不匹配时，错误会列出双方的协议版本和构建标识，用于定位需要更新的构建。

在 SSH 会话中，输入、选区和剪贴板由本地客户端处理。文本修改同步到远端 Session，保存写入远端文件，Git 命令在远端工作区执行。SSH 的连接选项参见 [OpenSSH ssh 手册](https://man.openbsd.org/ssh) 和 [ssh_config 手册](https://man.openbsd.org/ssh_config)。

Windows PowerShell 中路径含空格时请引用，例如 `zess --workspace "C:\Users\Alice\My Project"`。终端界面需要可交互终端。默认 `Ctrl-z` 从终端断开。`:q` 关闭当前编辑窗格，关闭最后一个编辑窗格时会检查整个会话是否有未保存内容。检查通过后退出客户端。
