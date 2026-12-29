package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.io.IOException

sealed interface SignInState {
    data object Idle : SignInState

    data object Requesting : SignInState

    data class Waiting(
        val userCode: String,
        val verificationUrl: String,
    ) : SignInState

    data class Failed(
        val message: String,
    ) : SignInState
}

class ChatGptSignIn(
    private val login: ChatGptLogin = ChatGptLogin(),
    private val save: (ChatGptTokens) -> Unit,
) {
    private val mutable = MutableStateFlow<SignInState>(SignInState.Idle)
    val state: StateFlow<SignInState> = mutable.asStateFlow()

    suspend fun run(): Boolean {
        mutable.value = SignInState.Requesting
        val code =
            try {
                login.requestCode()
            } catch (error: IllegalStateException) {
                mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
                return false
            } catch (error: IllegalArgumentException) {
                mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
                return false
            } catch (_: IOException) {
                mutable.value = SignInState.Failed("ChatGPT sign-in could not reach the network.")
                return false
            }
        mutable.value = SignInState.Waiting(code.userCode, code.verificationUrl)
        return try {
            save(login.awaitApproval(code))
            mutable.value = SignInState.Idle
            true
        } catch (error: IllegalStateException) {
            mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (error: IllegalArgumentException) {
            mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (_: IOException) {
            mutable.value = SignInState.Failed("ChatGPT sign-in could not reach the network.")
            false
        }
    }

    fun reset() {
        mutable.value = SignInState.Idle
    }
}
