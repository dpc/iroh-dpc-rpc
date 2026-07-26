/// Determines the server's next state after one hello handler returns.
///
/// The outcome does not write to the stream. The handler owns any reply and
/// should complete its application-level synchronization before returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloOutcome {
    /// Keep negotiating and serially accept another hello stream.
    Continue,
    /// Finish negotiation and begin concurrent ordinary RPC dispatch.
    Promote,
    /// Close the connection without accepting another stream.
    ///
    /// Connection closure can preempt buffered stream data, so this outcome
    /// does not guarantee delivery of a reply written by the handler.
    Disconnect,
}
