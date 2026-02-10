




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

