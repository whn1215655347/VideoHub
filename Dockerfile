# syntax=docker/dockerfile:1
# VideoHub 容器镜像（多阶段构建）
#   构建：docker build -t videohub:local .
#         构建网络无法直连 crates.io 时加镜像源：
#         docker build --build-arg CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/ -t videohub:local .
#   运行：docker compose up -d
FROM rust:1-bookworm AS build
# 可选：指定 cargo 镜像源（写入构建容器 /usr/local/cargo/config.toml）；留空则直连 crates.io
ARG CARGO_MIRROR=""
WORKDIR /src
COPY Cargo.toml ./
COPY src ./src
COPY assets ./assets
RUN if [ -n "$CARGO_MIRROR" ]; then \
      printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n' "$CARGO_MIRROR" > /usr/local/cargo/config.toml; \
    fi && cargo build --release

FROM debian:bookworm-slim
# ffmpeg 用于缩略图 / 探测 / 清晰度转码；curl、tar 用于对象存储代理、Webhook 推送、备份打包
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl tar ffmpeg tzdata \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/videohub /app/videohub
ENV VIDEOHUB_ADMIN_PASS=change-me \
    TZ=Asia/Shanghai
VOLUME ["/data", "/media"]
EXPOSE 8180 8443
ENTRYPOINT ["/app/videohub"]
CMD ["--media", "/media", "--listen", "0.0.0.0:8180", "--data", "/data", "--https-port", "8443"]