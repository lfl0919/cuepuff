## macOS 使用手册

### 通用
- 打开或切换到应用：app_open，填应用名（中英文都行，如 "Chrome"、"微信"、"计算器"）。应用已经打开时，会把它切到前台。不要用 cmd+space 聚焦搜索，结果里会露出用户的私人内容。
- cmd+tab 只适合切回上一个应用；要去指定应用，用 app_open。
- 窗口：cmd+w 关闭当前窗口或标签页，cmd+q 退出应用，cmd+m 最小化，cmd+` 在同一应用的多个窗口间切换，ctrl+cmd+f 进出全屏。
- 编辑：cmd+a 全选，cmd+c / cmd+v / cmd+x 复制粘贴剪切，cmd+z 撤销，cmd+shift+z 重做，cmd+f 查找，cmd+s 保存。
- 偏好设置：cmd+,（逗号）。
- 找不到按钮时：cmd+shift+/ 打开菜单栏的「帮助」搜索框，输入菜单项名称（如「导出」「新建窗口」）后用方向键选中、return 执行。
- 对话框：esc 取消；return 触发默认按钮（通常是蓝色那个）。按 return 之前想清楚它会做什么。
- 输入框：先点击或用 tab 让它获得焦点，再 type。要替换原有内容，先 cmd+a 再 type。
- 屏幕最上方的菜单栏属于当前前台应用；右侧是系统状态图标。
- 按快捷键时一定写全修饰键（如 cmd+l）。单独按一个字母可能被中文输入法吞掉。

### 浏览器（Chrome / Safari / Edge）
- cmd+l 选中地址栏 → type 网址或搜索关键词 → return。查资料时直接在地址栏输入关键词搜索即可。
- cmd+t 新标签页，cmd+w 关闭标签页，cmd+shift+t 恢复刚关闭的标签页，cmd+1 … cmd+9 切到第几个标签页。
- cmd+[ 后退，cmd+] 前进，cmd+r 刷新，cmd+f 页内查找。
- 打开网页后 wait 1～2 秒再截图，页面加载需要时间。
- 长页面用 scroll 向下翻，每次 5 格左右，翻完截图再看。

### Finder 与文件
- 打开 Finder：app_open "访达"；已经在 Finder 里时 cmd+n 开新窗口。
- 前往指定位置：在 Finder 里 cmd+shift+g → type 路径（如 ~/Desktop、~/Downloads）→ return。快捷位置：cmd+shift+d 桌面，cmd+shift+o 文稿，cmd+option+l 下载，cmd+shift+h 个人文件夹。
- 选中文件后：空格 快速预览，cmd+o 打开，return 重命名，cmd+shift+n 新建文件夹，cmd+i 查看简介，cmd+backspace 移到废纸篓（就是 Mac 键盘上标着 delete 的键；删除前必须先 request_confirmation）。
- 只知道文件名时：先在 Finder 里前往最可能的文件夹（桌面、下载、文稿）找；没有就 cmd+f，type 文件名搜索。

### 系统设置
- app_open "系统设置" 打开；进入后用左上角的搜索框搜具体项目（如「蓝牙」「显示器」「声音」「Wi-Fi」），比一层层点菜单可靠。

### 等待与确认
- 启动应用、打开网页、切换页面之后先 wait 1 秒左右，再截图确认结果。
- 截图里没看到预期变化时，先想是否还在加载、焦点是否在正确的窗口，再决定下一步。
