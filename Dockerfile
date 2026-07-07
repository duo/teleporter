# Pinned to a rustc that satisfies the dependency graph's MSRV (image 0.25.10 needs 1.88, the icu
# stack needs 1.86). The old 1.85.1 pin no longer builds the committed Cargo.lock. Builder and
# runtime share the same alpine release so the dynamically-linked musl binary matches at runtime.
FROM rust:1.96-alpine3.23 AS builder

# build-base (cc), clang/clang-dev (libclang for bindgen via libsql-ffi) and cmake (libsql-ffi's
# build script shells out to it) live in alpine `main`. rlottie-dev (animated .tgs Lottie sticker
# rendering) + pkgconf (the rlottie-sys crate locates the lib via pkg-config) live in `community`.
# The reqwest stack is rustls-only, so there is no libssl build dep.
RUN echo "https://dl-cdn.alpinelinux.org/alpine/v3.23/community" >> /etc/apk/repositories \
    && apk add --no-cache --update --no-progress \
       build-base clang clang-dev cmake rlottie-dev pkgconf

WORKDIR /build

COPY ./ .

# Two crates each statically link their OWN bundled SQLite C library: libsqlite3-sys (sqlx-sqlite
# turns on its `bundled` feature — verified: cargo tree shows libsqlite3-sys feats=bundled, and the
# compiled rlib contains a sqlite3.o) and libsql-ffi (grammers-session's sqlite-storage). On GNU ld
# (alpine/musl) their identical sqlite3_* symbols collide at static-link time; macOS ld64 tolerates
# it, which is why this only bites the Linux release build. --allow-multiple-definition takes the
# first (both are SQLite-ABI compatible). The clean long-term fix is to drop one bundled copy — e.g.
# a non-sqlite grammers session backend, but that trades away SqliteSession's durable persistence.
RUN set -ex \
    && cd /build \
    && RUSTFLAGS="-C target-feature=-crt-static -C link-arg=-Wl,--allow-multiple-definition" \
       cargo build --release --locked

FROM alpine:3.23

# ffmpeg (video sticker/voice transcode) and rlottie (animated .tgs Lottie sticker rendering) live
# in the stable v3.23 community repo; pin to the same release as the base image to avoid an edge
# libc mismatch. No libssl runtime dep — rustls is statically linked.
RUN echo "https://dl-cdn.alpinelinux.org/alpine/v3.23/community" >> /etc/apk/repositories \
    && apk add --no-cache --update --no-progress ffmpeg rlottie tzdata \
    && cp /usr/share/zoneinfo/Asia/Shanghai /etc/localtime \
    && echo "Asia/Shanghai" > /etc/timezone
#&& apk del --quiet --no-progress tzdata

COPY --from=builder /build/target/release/teleporter /usr/bin/teleporter

WORKDIR /data

ENTRYPOINT [ "/usr/bin/teleporter" ]
