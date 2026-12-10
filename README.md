




### 构建与下载

本项目通过 GitHub Actions 自动构建静态链接的 Linux 二进制文件（支持 `arm-unknown-linux-musleabihf`、`aarch64-unknown-linux-musl`、`x86_64-unknown-linux-musl`）。推送 `v*` 标签（如 `v0.2.0`）时会自动创建 Release 并上传各架构产物及 `.sha256` 校验文件。

树莓派（ARMv6 硬浮点，如 Pi 1 Model B）请从 Releases 下载 `hwrng_service-arm-unknown-linux-musleabihf` 并安装到 `/usr/local/bin/hwrng_service`。

### service install

write to systemd daemon file 
`/etc/systemd/system/hwrng_service.service`
with 
```
[Unit]
Description=Hardware RNG REST API Service
# 确保在网络就绪后启动
After=network.target

ConditionPathExists=/dev/hwrng

[Service]
# 使用专用用户和组
User=hwrng
Group=hwrng
# 确保 hwrng 用户对缓存目录有读写权限
# 我们可以让服务启动前自动创建目录并授权
ExecStartPre=+/bin/mkdir -p /data/random_cache
ExecStartPre=+/bin/chown -R hwrng:hwrng /data/random_cache
ExecStartPre=+/bin/chmod 0700 /data/random_cache

ExecStart=/usr/local/bin/hwrng_service \
    --host 0.0.0.0 \
    --port 3000 \
    --rng-source /dev/hwrng \
    --max-mem-size 10485760 \
    --cache-file /data/random_cache/cache.bin
# 总是自动重启 (如果程序崩溃)
Restart=always
# 重启间隔时间
RestartSec=5
# 日志输出重定向 (systemd 会自动处理，通过 journalctl 查看)
StandardOutput=journal
StandardError=journal

# 安全性增强 (可选，限制服务只能访问必要的路径)
# ProtectSystem=full

[Install]
# 在多用户模式下启用 (标准的运行级别)
WantedBy=multi-user.target
```

