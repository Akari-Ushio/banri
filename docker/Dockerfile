# 运行镜像：只放一个静态编译的程序。编译在开发机上做（见 build.sh），不在服务器上编译。
FROM alpine:3.22
COPY banri /usr/local/bin/banri
# 时区：日志、网页上的时间按日本时间显示（不依赖联网装 tzdata）
COPY localtime /etc/localtime
ENV BANRI_DATA=/data
VOLUME /data
EXPOSE 7893
HEALTHCHECK --interval=5m --timeout=10s CMD wget -q -O /dev/null http://127.0.0.1:7893/ || exit 1
ENTRYPOINT ["/usr/local/bin/banri"]
CMD ["serve", "--listen", "0.0.0.0:7893", "--interval", "15"]
