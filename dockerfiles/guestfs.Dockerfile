FROM ubuntu:22.04

ARG USER=local
ARG UID=1000
ARG GID=1000

ENV DEBIAN_FRONTEND noninteractive
ENV TZ="UTC"

RUN groupadd -g $GID -r $USER \
    && useradd -u $UID -g $USER -r -s /bin/false -d /home/$USER $USER

RUN apt-get update && apt-get install -y tzdata && apt-get install -y net-tools vim man file 
RUN yes | unminimize
RUN apt-get update -y && apt-get upgrade -y && apt-get install -y ubuntu-minimal \
    ubuntu-server-minimal \
    linux-image-virtual \
    systemd-sysv \
    libguestfs-tools \
    qemu \
    fdisk \
    swtpm \
    swtpm-tools  \
    sudo \
    systemd \
    nano \
    wget \
    curl \
    perl \
    tar \
    man \
    adduser \
    netstat-nat \
    net-tools \
    w3m
RUN chmod +r /boot/vmlinuz-*

RUN mkdir -p /home/local/ && touch /home/local/.guestfish && chown $USER:$USER -R /home/local

USER $USER