#!/system/bin/sh
# post-fs-data：在 /data 挂载好之后、zygote 启动之前运行。
#
# 这里只做一件事：确保工作目录存在且可写。
# /data/local/tmp 在绝大多数设备上已经存在，但个别 ROM 会清掉。

MODDIR=${0%/*}

mkdir -p /data/local/tmp
chmod 0771 /data/local/tmp
chown shell:shell /data/local/tmp 2>/dev/null

# SELinux 上下文。设置失败不致命（有些内核不带 chcon）。
chcon u:object_r:shell_data_file:s0 /data/local/tmp 2>/dev/null

log -t bsh-server "工作目录就绪: /data/local/tmp"
