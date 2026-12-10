FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq && apt-get install -y -qq fuse3 git autoconf automake gcc make perl sudo >/dev/null 2>&1
RUN git clone -q --depth 1 https://github.com/pjd/pjdfstest /pjd && cd /pjd && autoreconf -ifs >/dev/null 2>&1 && ./configure >/dev/null 2>&1 && make -s pjdfstest >/dev/null 2>&1
