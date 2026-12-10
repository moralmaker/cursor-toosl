UPDATE releases
SET
  changelog_title = 'Cursor 3.27 对话与长上下文',
  changelog_body = '## 这一版做了什么

1.1.4 修好 Cursor 3.27 里自定义模型对话连不上，以及对话变长后连续报错的问题。

### 对话

- Cursor 3.27 的 Agent 对话可以走本地自定义模型，不再出现 “The server failed 4 times”
- 官方模型仍然发给 Cursor，不会记入本地调用记录
- 提示词超过模型上下文时，会丢掉较早的消息再请求，避免同一条超长对话反复失败
- 系统提示和技能说明会保留；较早的工具结果可能被裁掉
- 上一轮的思考过程不会带到下一轮，已经显示的回答正文会保留

### 安全

- 打开安装 CA 的终端时，只接受本机生成的安装命令
- 本地管理接口不再接受局域网网页的跨源访问
- 广告图不再跟随跳转到内网地址
- TAB 限流按真实连接地址计算，不再信任客户端自报的转发地址

> 若应用内更新不可用，仍可从下载页或 GitHub Releases 获取同一版本。',
  changelog_visible = 1,
  updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
WHERE version = '1.1.4';
