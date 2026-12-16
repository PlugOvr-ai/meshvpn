# Image for the end-to-end tests: a Linux machine with what meshvpn's features touch.
# The meshvpn binary under test is copied into each container at runtime.
# Debian's official image, from its mirror on AWS (Docker Hub refuses pulls from CI runners at times).
FROM public.ecr.aws/debian/debian:stable-slim
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
      openssh-server openssh-client sudo iproute2 iputils-ping procps netcat-openbsd \
      python3 iptables conntrack curl ca-certificates tinyproxy tar rsync sshfs fuse3 \
      xterm x11-apps x11-xserver-utils xclip pulseaudio pulseaudio-utils >/dev/null \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /run/sshd && ssh-keygen -A \
 && useradd -m -s /bin/bash agent
COPY fixtures/torchrun /usr/local/bin/torchrun
COPY fixtures/desktop_client.py fixtures/console_driver.py /usr/local/bin/
RUN chmod 755 /usr/local/bin/torchrun /usr/local/bin/desktop_client.py /usr/local/bin/console_driver.py
CMD ["/usr/sbin/sshd", "-D", "-e"]
