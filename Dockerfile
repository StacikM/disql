# DisQL in Docker. The image is built from the static Linux release binaries
# (see .github/workflows/release.yml), so it's tiny and needs nothing else.
#
#   docker run -it -v disql:/data ghcr.io/stacikm/disql setup      # first time: answer the questions
#   docker run -d --name disql --restart unless-stopped \
#     -v disql:/data -p 127.0.0.1:8080:8080 -p 127.0.0.1:5432:5432 ghcr.io/stacikm/disql
FROM alpine:3.21

# Built by the release workflow: dist/disql-amd64 and dist/disql-arm64.
ARG TARGETARCH
COPY --chmod=755 dist/disql-${TARGETARCH} /usr/local/bin/disql

# disql.toml and backups/ live here. Mount a volume so they survive.
WORKDIR /data
VOLUME /data

# Inside a container the servers have to listen on every address to be reachable.
ENV DISQL_HTTP_LISTEN=0.0.0.0:8080 \
    DISQL_PG_LISTEN=0.0.0.0:5432 \
    DISQL_NO_UPDATE_CHECK=1
EXPOSE 8080 5432

ENTRYPOINT ["disql"]
CMD ["serve"]
