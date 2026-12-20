# 运行镜像：只放一个静态编译的程序，镜像里不编译。
# 构建上下文里按架构放好程序：bin/amd64/banri、bin/arm64/banri，另放 localtime、LICENSE（发版时由 .github/workflows/release.yml 准备，
# 本地见 build.sh），buildx 按目标平台的 TARGETARCH 取对应的那个。
FROM alpine:3.22
ARG TARGETARCH
COPY bin/${TARGETARCH}/banri /usr/local/bin/banri
# 时区：日志、网页上的时间按日本时间显示（不依赖联网装 tzdata）
COPY localtime /etc/localtime
# 许可证随镜像分发
COPY --chmod=0644 LICENSE /licenses/LICENSE
ENV BANRI_DATA=/data
VOLUME /data
EXPOSE 7893
HEALTHCHECK --interval=5m --timeout=10s CMD wget -q -O /dev/null http://127.0.0.1:7893/ || exit 1
ENTRYPOINT ["/usr/local/bin/banri"]
CMD ["serve", "--listen", "0.0.0.0:7893", "--interval", "15"]
