# 运行镜像：只放一个静态编译的程序，镜像里不编译。
# 构建上下文里按架构放好程序：bin/amd64/banri、bin/arm64/banri，另放 localtime、LICENSE（发版时由 .github/workflows/release.yml 准备，
# 本地见 build.sh），buildx 按目标平台的 TARGETARCH 取对应的那个。
# 时区数据与架构无关：在构建机自己的平台上装，再整目录拷进目标镜像，跨架构构建不需要 QEMU。
FROM --platform=$BUILDPLATFORM alpine:3.22 AS tz
RUN apk add --no-cache tzdata

FROM alpine:3.22
ARG TARGETARCH
COPY bin/${TARGETARCH}/banri /usr/local/bin/banri
# 时区：支持用 TZ 传 IANA 时区名（如 Asia/Shanghai）；不设 TZ 时按日本时间显示
COPY --from=tz /usr/share/zoneinfo /usr/share/zoneinfo
COPY localtime /etc/localtime
# 许可证随镜像分发
COPY --chmod=0644 LICENSE /licenses/LICENSE
ENV BANRI_DATA=/data
VOLUME /data
EXPOSE 7893
HEALTHCHECK --interval=5m --timeout=10s CMD wget -q -O /dev/null http://127.0.0.1:7893/ || exit 1
ENTRYPOINT ["/usr/local/bin/banri"]
CMD ["serve", "--listen", "0.0.0.0:7893", "--interval", "15"]
