/** 无采集、无任务、无外部 STUN。SkyBridge 额外验证服务端的会话确认。 */
type Answer = { session: { id: string }; transport: { sdp: string } };
type ProbeTransport = {
  verifySession?: boolean;
  signal: (sdp: string) => Promise<Answer>;
  hangup: (id: string) => Promise<void>;
};

// 只读取有限大小的确认事件，不执行数据通道指令，不把远端正文传给界面或日志。
function createdSession(data: unknown): string | undefined {
  const limit = 256 * 1024;
  if (data instanceof ArrayBuffer && data.byteLength <= limit) data = new TextDecoder().decode(data);
  if (typeof data !== "string" || data.length > limit) return;
  try {
    const event = JSON.parse(data);
    if (event?.type === "session.created") {
      return typeof event.session?.id === "string" ? event.session.id : "";
    }
  } catch { /* 忽略其他帧 */ }
}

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
  let awaitingSession = false;
  let finished = false;
  let stop: (error: Error) => void;
  const stopped = new Promise<never>((_, reject) => { stop = reject; });
  const abort = () => stop(Error("cancelled"));
  const deadline = setTimeout(() => stop(Error(awaitingSession ? "session_timeout" : "peer_timeout")), 45_000);
  signal.addEventListener("abort", abort, { once: true });
  const untilStopped = <T,>(task: Promise<T>) => Promise.race([task, stopped]);
  try {
    // 仅协商音频能力。没有音轨或播放设备。
    if (transport.verifySession) peer.addTransceiver("audio", { direction: "sendrecv" });
    const video = peer.addTransceiver("video", { direction: "sendonly" });
    const codecs = globalThis.RTCRtpSender?.getCapabilities?.("video")?.codecs
      .filter(codec => codec.mimeType.toLowerCase() === "video/h264");
    if (codecs?.length && video.setCodecPreferences) video.setCodecPreferences(codecs);
    channel = peer.createDataChannel(transport.verifySession ? "skydive-events" : "oai-events",
      { id: 0, ordered: true, negotiated: true });
    const offer = await untilStopped(peer.createOffer());
    if (!/^a=rtpmap:\d+ H264\//im.test(offer.sdp ?? "")) throw Error("h264_unavailable");
    if (transport.verifySession && !/^a=rtpmap:\d+ opus\/48000/im.test(offer.sdp ?? "")) {
      throw Error("opus_unavailable");
    }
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
    // 有的服务在 setRemoteDescription 返回前就发出确认，先注册再设置远端描述。
    const created = transport.verifySession ? new Promise<void>(resolve => {
      channel!.binaryType = "arraybuffer";
      channel!.onmessage = event => {
        const id = createdSession(event.data);
        if (id === undefined) return;
        if (!id || id !== answer.session.id) stop(Error("session_mismatch"));
        else resolve();
      };
    }) : null;
    await untilStopped(peer.setRemoteDescription({ type: "answer", sdp: answer.transport.sdp }));
    if (channel.readyState !== "open") {
      await untilStopped(new Promise<void>(resolve => { channel!.onopen = () => resolve(); }));
    }
    if (created) {
      awaitingSession = true;
      await untilStopped(created);
    }
  } finally {
    finished = true;
    clearTimeout(deadline);
    signal.removeEventListener("abort", abort);
    peer.onconnectionstatechange = peer.onicegatheringstatechange = null;
    if (channel) {
      channel.onopen = channel.onerror = channel.onclose = channel.onmessage = null;
      channel.close();
    }
    peer.close();
    if (sessionId) await transport.hangup(sessionId).catch(() => {});
  }
}
