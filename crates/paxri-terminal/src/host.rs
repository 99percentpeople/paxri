//! One single-use PTY or piped program. The gateway owns authorization and quota.
mod pipe;

use crate::{
    Frame, READY, Size,
    pty::{CommandBuilder, Output, Session},
};
use anyhow::{Result, bail};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

pub struct Command(Child);

enum Child {
    Terminal(Session, async_channel::Receiver<Output>),
    Pipe(pipe::Process),
}

impl Command {
    pub fn spawn(builder: CommandBuilder, size: Option<Size>, clear_env: bool) -> Result<Self> {
        Ok(Self(match size {
            Some(size) => {
                let (session, events) = Session::spawn(builder, size.into())?;
                Child::Terminal(session, events)
            }
            None => Child::Pipe(pipe::Process::spawn(builder, clear_env)?),
        }))
    }

    pub async fn serve(
        self,
        mut recv: impl AsyncRead + Unpin,
        mut send: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let (session, output) = match self.0 {
            Child::Pipe(process) => return pipe::serve(process, recv, send).await,
            Child::Terminal(session, output) => (session, output),
        };
        send.write_u8(READY).await?;
        let input = async {
            loop {
                match Frame::read(&mut recv).await? {
                    Frame::Data(bytes) => {
                        if session.input.send(bytes).await.is_err() {
                            // The shell is exiting. The output task still owns its trailing bytes and status.
                            return std::future::pending().await;
                        }
                    }
                    Frame::Resize(size) => session.resize(size.into()),
                    Frame::Exit(_) => {
                        return Err(anyhow::anyhow!("unexpected exit from terminal client"));
                    }
                }
            }
        };
        let stream_output = async {
            loop {
                match output.recv().await? {
                    Output::Bytes(bytes) | Output::Replay(bytes) => {
                        Frame::Data(bytes).write(&mut send).await?
                    }
                    Output::Exited(result) => {
                        return Frame::Exit(result?.exit_code()).write(&mut send).await;
                    }
                    Output::Error(error) => bail!("terminal I/O: {error}"),
                }
            }
        };
        let result = tokio::select! {
            biased;
            result = stream_output => result,
            result = input => result,
        };
        drop(session);
        result?;
        send.shutdown().await?;
        Ok(())
    }
}
