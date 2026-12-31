#!/bin/bash
# 用 ffmpeg 生成测试视频与字幕素材（放到 /opt/videohub/media）
set -e
FF=/usr/local/bin/ffmpeg
M=/opt/videohub/media
mkdir -p "$M/演示" "$M/短片"
rm -f "$M"/演示/* "$M"/短片/*

echo "[1] 01-开场测试.mp4  (1280x720 45s h264+aac)"
$FF -hide_banner -loglevel error -y -f lavfi -i "testsrc2=size=1280x720:rate=30" -f lavfi -i "sine=frequency=440:duration=45" \
  -t 45 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -b:a 96k -movflags +faststart "$M/演示/01-开场测试.mp4"

cat > "$M/演示/01-开场测试.srt" <<'EOF'
1
00:00:01,000 --> 00:00:05,000
欢迎使用 VideoHub，这是第一条中文测试字幕。

2
00:00:06,000 --> 00:00:11,000
测试 SRV 字幕自动转换为 WebVTT 并在浏览器内渲染。

3
00:00:12,000 --> 00:00:18,000
拖动进度条可以验证 Range 流式播放是否正常。

4
00:00:20,000 --> 00:00:26,000
刷新页面后，播放进度应当自动恢复。
EOF

cat > "$M/演示/01-开场测试.en.srt" <<'EOF'
1
00:00:01,000 --> 00:00:05,000
Welcome to VideoHub. This is the English test subtitle.

2
00:00:06,000 --> 00:00:11,000
SRT files are converted to WebVTT on the fly.

3
00:00:12,000 --> 00:00:18,000
Drag the progress bar to verify HTTP Range streaming.

4
00:00:20,000 --> 00:00:26,000
Your playback position should be restored after reload.
EOF

echo "[2] 02-色彩渐变.mp4 (1280x720 30s h264+aac, ASS 字幕)"
$FF -hide_banner -loglevel error -y -f lavfi -i "gradients=size=1280x720:rate=30:c0=0x1c2a3f:c1=0x66c2a0:speed=0.05" -f lavfi -i "sine=frequency=330:duration=30" \
  -t 30 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -b:a 96k -movflags +faststart "$M/演示/02-色彩渐变.mp4"

cat > "$M/演示/02-色彩渐变.zh.ass" <<'EOF'
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:06.00,Default,,0,0,0,,{\an2\fs40}这是 ASS 字幕：{\b1}加粗{\b0} 与 \N 换行测试
Dialogue: 0,0:00:07.00,0:00:12.00,Default,,0,0,0,,第二行 ASS 字幕，逗号, 应当保留
Dialogue: 0,0:00:14.00,0:00:20.00,Default,,0,0,0,,{\an2\fs40}第三行：测试 HTML <转义> & 符号
EOF

echo "[3] 03-MKV容器示例.mkv (10s, 浏览器通常不支持)"
$FF -hide_banner -loglevel error -y -f lavfi -i "smptebars=size=640x360:rate=25" -f lavfi -i "sine=frequency=550:duration=10" \
  -t 10 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -b:a 64k "$M/演示/03-MKV容器示例.mkv"

echo "[4] 04-竖屏短片.mp4 (720x1280 15s)"
$FF -hide_banner -loglevel error -y -f lavfi -i "gradients=size=720x1280:rate=30:c0=0x3f1c2a:c1=0xc2a066:speed=0.08" -f lavfi -i "sine=frequency=220:duration=15" \
  -t 15 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -b:a 96k -movflags +faststart "$M/短片/04-竖屏短片.mp4"

echo "[5] 05-VP9网页视频.webm (640x360 9s vp9+opus)"
$FF -hide_banner -loglevel error -y -f lavfi -i "testsrc=size=640x360:rate=25" -f lavfi -i "sine=frequency=660:duration=9" \
  -t 9 -c:v libvpx-vp9 -b:v 400k -deadline realtime -cpu-used 8 -c:a libopus -b:a 48k "$M/演示/05-VP9网页视频.webm"

echo "---- 结果 ----"
find "$M" -type f -printf "%10s  %p\n" | sort -k2