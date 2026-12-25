// Subscriber bookkeeping of src/cli/redis/listener.rs, for a single Pub/Sub
// channel on a healthy connection. Each action is one atomic section of the
// code; src/cli/redis/listener/mbt.rs replays traces of this spec against it.
module redis_listener {
  type Pc = Idle | Waiting | Live | Done

  pure val SUBSCRIBERS = Set(1, 2, 3)

  // 0 = no entry in `senders`; otherwise the number of the stored Sender.
  var entry: int
  // Number of the Sender each subscriber was given; 0 = none yet.
  var senderOf: int -> int
  var nextSender: int
  var pc: int -> Pc
  // Whether the Redis server currently delivers the channel to us.
  var serverSub: bool
  // Spawned UNSUBSCRIBE tasks that have not taken the sink lock yet.
  var pendingUnsub: int

  // Subscribers holding a live broadcast::Receiver.
  val receivers = SUBSCRIBERS.filter(s => Set(Waiting, Live).contains(pc.get(s)))

  action init = all {
    entry' = 0,
    senderOf' = SUBSCRIBERS.mapBy(_ => 0),
    nextSender' = 1,
    pc' = SUBSCRIBERS.mapBy(_ => Idle),
    serverSub' = false,
    pendingUnsub' = 0,
  }

  // register_subscriber(): get-or-insert the Sender and take a Receiver.
  action register(s) = all {
    pc.get(s) == Idle,
    val sender = if (entry == 0) nextSender else entry
    all {
      entry' = sender,
      nextSender' = if (entry == 0) nextSender + 1 else nextSender,
      senderOf' = senderOf.set(s, sender),
    },
    pc' = pc.set(s, Waiting),
    serverSub' = serverSub,
    pendingUnsub' = pendingUnsub,
  }

  // issue_subscribe(): SUBSCRIBE under the sink lock.
  action issueSubscribe(s) = all {
    pc.get(s) == Waiting,
    pc' = pc.set(s, Live),
    serverSub' = true,
    entry' = entry,
    nextSender' = nextSender,
    senderOf' = senderOf,
    pendingUnsub' = pendingUnsub,
  }

  // The client goes away, possibly while subscribe() is still pending.
  action disconnect(s) = all {
    receivers.contains(s),
    pc' = pc.set(s, Done),
    val others = receivers.exclude(Set(s)).filter(o => senderOf.get(o) == entry)
    val last = entry != 0 and others == Set()
    all {
      entry' = if (last) 0 else entry,
      pendingUnsub' = if (last) pendingUnsub + 1 else pendingUnsub,
    },
    nextSender' = nextSender,
    senderOf' = senderOf,
    serverSub' = serverSub,
  }

  // unsubscribe_if_unused(): re-checks `senders` under the sink lock.
  action runUnsubscribe = all {
    pendingUnsub > 0,
    pendingUnsub' = pendingUnsub - 1,
    serverSub' = if (entry == 0) false else serverSub,
    entry' = entry,
    nextSender' = nextSender,
    senderOf' = senderOf,
    pc' = pc,
  }

  action step = {
    nondet s = SUBSCRIBERS.oneOf()
    any {
      register(s),
      issueSubscribe(s),
      disconnect(s),
      runUnsubscribe,
    }
  }

  val live = SUBSCRIBERS.filter(s => pc.get(s) == Live)

  // send_notification() finds the Sender of every live stream.
  val routed = live.forall(s => senderOf.get(s) == entry)
  // Redis delivers the channel for as long as a stream is live.
  val delivered = live != Set() implies serverSub
  // Once everyone has left and cleanup has run, nothing is left behind.
  val released =
    (receivers == Set() and pendingUnsub == 0) implies (entry == 0 and not(serverSub))

  val safe = routed and delivered and released
}
