#!/bin/bash
# VideoHub 部署脚本（在 Linux 服务器上以 root 执行）
set -e
APP_DIR=/opt/videohub
mkdir -p "$APP_DIR/data/thumbs" "$APP_DIR/media"
install -m 0755 /root/videohub/target/release/videohub "$APP_DIR/videohub"

# 管理密码环境文件（0600，不放进命令行）
if [ ! -f /etc/videohub.env ]; then
  if [ -n "$VIDEOHUB_ADMIN_PASS" ]; then
    echo "VIDEOHUB_ADMIN_PASS=$VIDEOHUB_ADMIN_PASS" > /etc/videohub.env
  else
    echo "!! 缺少 /etc/videohub.env（需写入 VIDEOHUB_ADMIN_PASS=<管理密码>，权限 600）" >&2
    exit 1
  fi
fi
chmod 600 /etc/videohub.env

install -m 0600 /root/videohub/deploy/videohub.service /etc/systemd/system/videohub.service
systemctl daemon-reload
systemctl enable videohub.service
systemctl restart videohub.service
sleep 1
systemctl --no-pager --lines=8 status videohub.service | sed -n '1,12p'
ss -lntp | grep -E ':(8180|8443) ' || true