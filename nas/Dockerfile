# An rsync daemon that serves one folder to the runner hosts, and nothing else.
FROM alpine:3
RUN apk add --no-cache rsync
EXPOSE 873
CMD ["rsync", "--daemon", "--no-detach", "--config", "/etc/rsyncd/rsyncd.conf"]
