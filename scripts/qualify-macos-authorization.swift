#!/usr/bin/swift
// A LocalAuthentication probe. Its only mutation is an in-memory fixture receipt.
import Foundation
import LocalAuthentication

private enum Operation: String {
    case archive = "Archive fixture conversation Alpha"
    case restore = "Restore fixture conversation Alpha"
    case archiveBeta = "Archive fixture conversation Beta"
}

private enum Decision: Equatable {
    case approved
    case refused(domain: String, code: Int)

    init(success: Bool, error: Error?) {
        if success && error == nil {
            self = .approved
        } else {
            let failure = error as NSError?
            self = .refused(domain: failure?.domain ?? "missing error", code: failure?.code ?? 0)
        }
    }
}

// The prompt and effect come from the same captured operation. No caller can
// submit a result or redeem a grant over its request channel.
@MainActor
private final class Fixture {
    typealias Reply = @MainActor @Sendable (Decision) -> Void
    private var pending: UUID?
    private(set) var applied: [Operation] = []

    func submit(_ operation: Operation, evaluate: (String, @escaping Reply) -> Void,
                finished: @escaping Reply) -> Bool {
        guard pending == nil else { return false }
        let id = UUID()
        pending = id
        evaluate(operation.rawValue) { [weak self] decision in
            guard let self = self, self.pending == id else { return }
            self.pending = nil
            if decision == .approved {
                self.applied.append(operation)
            }
            finished(decision)
        }
        return true
    }

    func cancel() {
        pending = nil
    }
}

@MainActor
private func selfTest() {
    let fixture = Fixture()
    var replies: [Fixture.Reply] = []
    var reasons: [String] = []
    var decisions: [Decision] = []
    func submit(_ operation: Operation) -> Bool {
        fixture.submit(operation, evaluate: { reason, reply in
            reasons.append(reason)
            replies.append(reply)
        }, finished: { decision in
            decisions.append(decision)
        })
    }

    precondition(submit(.archive))
    precondition(!submit(.restore))
    precondition(!submit(.archiveBeta))
    precondition(reasons == [Operation.archive.rawValue] && fixture.applied.isEmpty)
    replies[0](.approved)
    precondition(fixture.applied == [.archive])

    // An identical operation is a new request and needs its own approval.
    precondition(submit(.archive))
    replies[0](.approved)
    precondition(fixture.applied == [.archive] && decisions == [.approved])
    fixture.cancel()
    precondition(submit(.restore))
    replies[1](.approved)
    precondition(fixture.applied == [.archive] && decisions == [.approved])
    let denied = Decision.refused(domain: LAError.errorDomain, code: LAError.userCancel.rawValue)
    replies[2](denied)
    replies[2](.approved)
    precondition(fixture.applied == [.archive] && decisions == [.approved, denied])
    precondition(submit(.archiveBeta))
    replies[3](.approved)
    precondition(fixture.applied == [.archive, .archiveBeta])
    print("PASS: binding, substitution, replay, cancellation, refusal")
}

private enum Probe: String {
    case approval = "--expect-approval"
    case cancel = "--expect-cancel"
    case noInteraction = "--expect-no-interaction"

    func passed(_ decision: Decision, _ applied: [Operation]) -> Bool {
        switch (self, decision) {
        case (.approval, .approved):
            return applied == [.archive]
        case (.cancel, .refused(LAError.errorDomain, LAError.userCancel.rawValue)):
            return applied.isEmpty
        case (.noInteraction, .refused(LAError.errorDomain, LAError.notInteractive.rawValue)):
            return applied.isEmpty
        default:
            return false
        }
    }
}

@MainActor
private func runProbe(_ probe: Probe) {
    let fixture = Fixture()
    let context = LAContext()
    context.touchIDAuthenticationAllowableReuseDuration = 0
    context.localizedFallbackTitle = ""
    context.interactionNotAllowed = (probe == .noInteraction)

    let release = ProcessInfo.processInfo.operatingSystemVersionString
    print("\(release) \(probe.rawValue)")
    precondition(fixture.submit(.archive, evaluate: { reason, reply in
        print("Requested: \(reason)")
        fflush(stdout)
        context.evaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, localizedReason: reason) {
            success, error in
            let decision = Decision(success: success, error: error)
            DispatchQueue.main.async {
                reply(decision)
            }
        }
    }, finished: { decision in
        context.invalidate()
        let receipt = fixture.applied.first?.rawValue ?? "none"
        print("LocalAuthentication: \(decision)")
        print("Applied: \(receipt)")
        exit(probe.passed(decision, fixture.applied) ? EXIT_SUCCESS : EXIT_FAILURE)
    }))

    // Bound the lifetime of the fixture and its prompt.
    DispatchQueue.main.asyncAfter(deadline: .now() + .seconds(60)) {
        fixture.cancel()
        context.invalidate()
        print("Timed out. Applied: none")
        exit(EXIT_FAILURE)
    }
}

let arguments = Array(CommandLine.arguments.dropFirst())
guard getuid() != 0, ProcessInfo.processInfo.environment["CAGENTS_AGENT_AUTHORITY"] == nil else {
    print("Run from an external, non-root macOS user session.")
    exit(EXIT_FAILURE)
}
if arguments == ["--self-test"] {
    DispatchQueue.main.async {
        selfTest()
        exit(EXIT_SUCCESS)
    }
} else if arguments.count == 1, let probe = Probe(rawValue: arguments[0]) {
    DispatchQueue.main.async {
        runProbe(probe)
    }
} else {
    print("Usage: qualify-macos-authorization.swift --self-test | --expect-no-interaction | --expect-approval | --expect-cancel")
    exit(EXIT_FAILURE)
}
dispatchMain()
