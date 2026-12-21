/** 只测试 H.264 协商和数据通道。没有采集设备、任务指令、消息处理器或外部 STUN 服务。 */
type Answer = { session: { id: string }; transport: { sdp: string } };
type ProbeTransport = {
  signal: (sdp: string) => Promise<Answer>;
  hangup: (id: string) => Promise<void>;
};

export async function probeSkydive(
  transport: ProbeTransport,
  signal: AbortSignal,
  createPeer = () => new RTCPeerConnection({ iceServers: [] }),
): Promise<void> {
  if (signal.aborted) throw Error("cancelled");
  let peer: RTCPeerConnection;
  try {
    peer = createPeer();
  } catch {
    throw Error("webrtc_unavailable");
  }

  let channel: RTCDataChannel | undefined;
  let sessionId: string | undefined;
  let finished = false;
  let stop: (error: Error) => void;
  const stopped = new Promise<never>((_, reject) => { stop = reject; });
  const abort = () => stop(Error("cancelled"));
  const deadline = setTimeout(() => stop(Error("peer_timeout")), 45_000);
  signal.addEventListener("abort", abort, { once: true });
  const untilStopped = <T,>(task: Promise<T>) => Promise.race([task, stopped]);
  try {
    const video = peer.addTransceiver("video", { direction: "sendonly" });
    const codecs = globalThis.RTCRtpSender?.getCapabilities?.("video")?.codecs
      .filter(codec => codec.mimeType.toLowerCase() === "video/h264");
    if (codecs?.length && video.setCodecPreferences) video.setCodecPreferences(codecs);
    channel = peer.createDataChannel("oai-events", { id: 0, ordered: true, negotiated: true });
    const offer = await untilStopped(peer.createOffer());
    if (!/^a=rtpmap:\d+ H264\//im.test(offer.sdp ?? "")) throw Error("h264_unavailable");
    await untilStopped(peer.setLocalDescription(offer));
    // 非 trickle 协议，等本机候选收齐再提交一次完整的 offer。
    if (peer.iceGatheringState !== "complete") {
      await untilStopped(new Promise<void>(resolve => {
        peer.onicegatheringstatechange = () => {
          if (peer.iceGatheringState === "complete") resolve();
        };
      }));
    }
    const sdp = peer.localDescription?.sdp;
    if (!sdp) throw Error("invalid_offer");
    const answer = await untilStopped(transport.signal(sdp).then(async reply => {
      // 用户可以在 IPC 等待中取消或离开页面。晚到的租约也必须释放。
      if (finished) await transport.hangup(reply.session.id).catch(() => {});
      else sessionId = reply.session.id;
      return reply;
    }));
    peer.onconnectionstatechange = () => {
      if (peer.connectionState === "failed") stop(Error("peer_failed"));
    };
    channel.onerror = channel.onclose = () => stop(Error("peer_failed"));
    await untilStopped(peer.setRemoteDescription({ type: "answer", sdp: answer.transport.sdp }));
    if (channel.readyState !== "open") {
      await untilStopped(new Promise<void>(resolve => { channel!.onopen = () => resolve(); }));
    }
  } finally {
    finished = true;
    clearTimeout(deadline);
    signal.removeEventListener("abort", abort);
    peer.onconnectionstatechange = peer.onicegatheringstatechange = null;
    if (channel) {
      channel.onopen = channel.onerror = channel.onclose = null;
      channel.close();
    }
    peer.close();
    if (sessionId) await transport.hangup(sessionId).catch(() => {});
  }
}
