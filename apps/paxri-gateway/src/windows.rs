use anyhow::Result;
use clap::Parser;
use std::{ffi::OsString, time::Duration};
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
};

const NAME: &str = "paxriGateway";
define_windows_service!(service_entry, service_main);

pub fn dispatch() -> Result<()> {
    Ok(service_dispatcher::start(NAME, service_entry)?)
}

fn service_main(_: Vec<OsString>) {
    if let Err(e) = execute() {
        super::diagnostics::record_failure(&e);
    }
}

fn execute() -> Result<()> {
    let (sender, mut stop) = tokio::sync::watch::channel(false);
    let handle = service_control_handler::register(NAME, move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            sender.send_replace(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let report = |state: ServiceState, code: u32| {
        handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: u32::from(matches!(
                state,
                ServiceState::StartPending | ServiceState::StopPending
            )),
            wait_hint: if matches!(
                state,
                ServiceState::StartPending | ServiceState::StopPending
            ) {
                Duration::from_secs(20)
            } else {
                Duration::ZERO
            },
            process_id: None,
        })
    };
    report(ServiceState::StartPending, 0)?;
    if let Some(worker) = super::account::standard_worker()? {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::{WaitForSingleObject, TerminateProcess}};
        report(ServiceState::Running, 0)?;
        while unsafe { WaitForSingleObject(worker.as_raw_handle(), 250) } == WAIT_TIMEOUT {
            if *stop.borrow() {
                report(ServiceState::StopPending, 0)?;
                // An external service may disable IPC altogether.
                if unsafe { TerminateProcess(worker.as_raw_handle(), 0) } == 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                break;
            }
        }
        report(ServiceState::Stopped, paxri_ipc::windows_account::wait(worker)?)?;
        return Ok(());
    }
    let result = paxri_native::gateway::runtime()
        .map_err(anyhow::Error::from)
        .and_then(|rt| {
            rt.block_on(super::run(
                super::Options::parse(),
                &mut None,
                async {
                    stop.wait_for(|stopped| *stopped).await?;
                    report(ServiceState::StopPending, 0)?;
                    Ok(())
                },
                || Ok(report(ServiceState::Running, 0)?),
            ))
        });
    report(ServiceState::Stopped, u32::from(result.is_err()))?;
    result
}
